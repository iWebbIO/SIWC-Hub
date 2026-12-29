mod anthropic;
mod chat;
mod output;
mod sse;
#[cfg(test)]
mod tests;
mod usage;
use crate::models::UsageEvent;
use crate::state::{AppState, Refusal, TokenError};
use axum::{
    body::Body,
    extract::{rejection::JsonRejection, DefaultBodyLimit, MatchedPath, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use futures_util::stream::{self, BoxStream, StreamExt};
use output::Output;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sse::SseDecoder;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use usage::{extract_chat_usage, Tokens};

const MESSAGES: &str = "/v1/messages";
const CHAT: &str = "/v1/chat/completions";
const RESPONSES: &str = "/v1/responses";

/// Keeps clients and their idle timers alive while a model is thinking.
const KEEPALIVE: Duration = Duration::from_secs(10);
/// An upstream that sends nothing for this long is gone.
const IDLE_LIMIT: Duration = Duration::from_secs(600);

pub async fn start_proxy_server(state: Arc<AppState>) {
    loop {
        let port = state.config.read().await.proxy_port;
        let listener = match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(e) => {
                let message = format!("Port {port} is unavailable: {e}");
                tracing::warn!("{message}");
                *state.proxy_error.lock().unwrap() = Some(message);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = state.port_changed.notified() => {}
                }
                continue;
            }
        };
        let app = router(state.clone());
        state.proxy_running.store(true, Ordering::Relaxed);
        *state.proxy_error.lock().unwrap() = None;
        tracing::info!("SIWC Hub listening on http://127.0.0.1:{port}");
        let (stop, stopped) = oneshot::channel::<()>();
        // Streams in progress finish on the old port after a change.
        let mut server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        tokio::select! {
            _ = state.port_changed.notified() => {
                let _ = stop.send(());
            }
            result = &mut server => {
                tracing::error!("Proxy stopped: {result:?}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        state.proxy_running.store(false, Ordering::Relaxed);
    }
}

fn router(state: Arc<AppState>) -> Router {
    let local_origin = AllowOrigin::predicate(|origin, _| is_local_origin(origin));
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route("/v1/models/:id", get(model))
        .route(RESPONSES, post(generate))
        .route(CHAT, post(generate))
        .route(MESSAGES, post(generate))
        .fallback(unknown_route)
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .layer(
            CorsLayer::new()
                .allow_origin(local_origin)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .with_state(state)
}

/// The host of `name[:port]`, including a bracketed IPv6 address.
fn host_name(authority: &str) -> &str {
    match authority.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() => host,
        _ => authority,
    }
}

fn is_local_host(host: &str) -> bool {
    matches!(
        host_name(host).to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]" | "host.docker.internal" | "tauri.localhost"
    )
}

fn is_local_origin(origin: &HeaderValue) -> bool {
    origin.to_str().is_ok_and(|o| {
        o.split_once("://").is_some_and(|(scheme, rest)| {
            // Desktop apps and extensions have their own schemes, which no web
            // page can claim; the key still applies to them.
            matches!(
                scheme,
                "app" | "chrome-extension" | "moz-extension" | "vscode-webview"
            ) || matches!(scheme, "http" | "https" | "tauri") && is_local_host(rest)
        })
    })
}

/// Runs before a body is read. A web page must not reach this server, whether
/// cross-origin or by pointing its own name at 127.0.0.1.
async fn guard(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let path = request.uri().path();
    let anthropic = path.starts_with(MESSAGES)
        || headers.contains_key("anthropic-version")
        || headers.contains_key("x-api-key");
    let foreign_host = headers
        .get("host")
        .is_some_and(|h| !h.to_str().is_ok_and(is_local_host));
    let foreign_origin = headers.get("origin").is_some_and(|o| !is_local_origin(o));
    if foreign_host || foreign_origin {
        return error(
            anthropic,
            StatusCode::FORBIDDEN,
            "forbidden",
            "SIWC Hub only accepts local clients.",
        );
    }
    if path.starts_with("/v1/") && !authorized(&state, headers).await {
        return error(
            anthropic,
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "Invalid local SIWC Hub API key.",
        );
    }
    next.run(request).await
}

async fn unknown_route(request: Request) -> Response {
    error(
        request.headers().contains_key("anthropic-version"),
        StatusCode::NOT_FOUND,
        "not_found",
        "SIWC Hub does not serve this route.",
    )
}

fn header<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers.get(key)?.to_str().ok()
}

async fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let config = state.config.read().await;
    let key = config.proxy_api_key.as_str();
    let auth = header(headers, "authorization").unwrap_or_default();
    let bearer = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
        .unwrap_or(auth)
        .trim();
    // Compare digests, so timing says nothing about the key.
    let matches = |given: &str| Sha256::digest(given) == Sha256::digest(key);
    !key.is_empty() && (matches(bearer) || header(headers, "x-api-key").is_some_and(matches))
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let snap = state.snapshot().await;
    Json(json!({"status":"ok","proxy_base_url":snap.proxy_base_url,
        "routing_strategy":snap.routing_strategy,"accounts_total":snap.accounts.len(),
        "accounts_plan_enabled":snap.accounts.iter().filter(|a|a.plan_usage_enabled).count(),
        "accounts_ready":snap.accounts.iter().filter(|a|a.availability == "ready").count(),
        "pool":snap.pool}))
}

async fn model_list(state: &AppState) -> Vec<Value> {
    let accounts = state.accounts.read().await;
    let mut seen = std::collections::HashSet::new();
    let now = Utc::now();
    accounts
        .iter()
        .filter(|a| a.plan_usage_enabled)
        .flat_map(|a| &a.models)
        .filter(|m| seen.insert(&m.slug))
        .map(|m| {
            json!({"id":m.slug,"object":"model","created":now.timestamp(),"owned_by":"openai",
            "type":"model","display_name":m.display_name,"created_at":now.to_rfc3339()})
        })
        .collect()
}

async fn models(State(state): State<Arc<AppState>>) -> Response {
    let data = model_list(&state).await;
    Json(
        json!({"object":"list","first_id":data.first().map(|m|&m["id"]),
        "last_id":data.last().map(|m|&m["id"]),"has_more":false,"data":data}),
    )
    .into_response()
}

async fn model(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match model_list(&state)
        .await
        .into_iter()
        .find(|m| m["id"] == id.as_str())
    {
        Some(found) => Json(found).into_response(),
        None => error(
            false,
            StatusCode::NOT_FOUND,
            "model_not_found",
            "No connected account lists this model.",
        ),
    }
}

fn error_body(anthropic: bool, status: StatusCode, code: &str, message: &str) -> Value {
    let kind = match status.as_u16() {
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    };
    let mut value = json!({"error":{"type":kind,"message":message}});
    if anthropic {
        value["type"] = json!("error");
    } else {
        value["error"]["code"] = json!(code);
    }
    value
}

fn error(anthropic: bool, status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(error_body(anthropic, status, code, message))).into_response()
}

fn sanitize(body: &mut Value) {
    // Unsupported by the SIWC-OSS preview. Keep prompt_cache_key and options.
    if let Some(obj) = body.as_object_mut() {
        for name in [
            "background",
            "conversation",
            "max_output_tokens",
            "max_tool_calls",
            "metadata",
            "moderation",
            "multi_agent",
            "prompt",
            "prompt_cache_retention",
            "safety_identifier",
            "temperature",
            "top_logprobs",
            "top_p",
            "truncation",
            "user",
            "previous_response_id",
        ] {
            obj.remove(name);
        }
    }
    body["store"] = json!(false);
    body["stream"] = json!(true);
    if let Some(s) = body["input"].as_str() {
        body["input"] = json!([{"role":"user","content":s}]);
    } else if let Some(items) = body["input"].as_array_mut() {
        for item in items {
            if item["role"] == "system" {
                item["role"] = json!("developer");
            }
        }
    }
}

/// SIWC accepts client functions in namespaces. Replay their namespace on
/// subsequent turns, while exposing the original tool names to both clients.
fn group_tools(body: &mut Value) -> Result<(), &'static str> {
    for item in body["input"].as_array_mut().into_iter().flatten() {
        if item["type"] == "function_call" {
            item["namespace"] = json!("client");
        }
    }
    let Some(mut tools) = body.get_mut("tools").map(Value::take) else {
        return Ok(());
    };
    if body["tool_choice"]["type"] == "function" {
        let name = &body["tool_choice"]["name"];
        let tool = tools
            .as_array_mut()
            .and_then(|t| t.iter_mut().find(|t| t["name"] == *name))
            .ok_or("Selected tool is not defined.")?;
        tools = Value::Array(vec![tool.take()]);
        body["tool_choice"] = json!("required");
    }
    body["tools"] = json!([{"type":"namespace","name":"client","description":"Tools executed by the client.","tools":tools}]);
    Ok(())
}

fn classify(status: StatusCode, code: &str) -> Kind {
    match (status.as_u16(), code) {
        (429, _) | (_, "subscription_sharing_usage_limit_exceeded" | "rate_limit_exceeded") => {
            Kind::Refused(Refusal::RateLimited)
        }
        (401, _) => Kind::Refused(Refusal::Auth),
        (403, "subscription_sharing_user_not_eligible") => Kind::Refused(Refusal::NotEligible),
        (403, _) => Kind::Forbidden,
        // Temporary and tied to the account, so another one may do better.
        (_, "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable") => {
            Kind::Unavailable
        }
        (408 | 500 | 502 | 503 | 504 | 529, _) => Kind::Transient,
        _ => Kind::Other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Refused(Refusal),
    Forbidden,
    Unavailable,
    Transient,
    Other,
}

/// The status an error event inside a stream stands for.
fn event_status(code: &str) -> StatusCode {
    match code {
        "subscription_sharing_usage_limit_exceeded" | "rate_limit_exceeded" => {
            StatusCode::TOO_MANY_REQUESTS
        }
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        "subscription_sharing_user_not_eligible" => StatusCode::FORBIDDEN,
        "context_length_exceeded" | "invalid_request_error" | "invalid_prompt" => {
            StatusCode::BAD_REQUEST
        }
        "server_is_overloaded" | "overloaded" => StatusCode::from_u16(529).unwrap(),
        _ => StatusCode::BAD_GATEWAY,
    }
}

/// Code and message of an `error` or `response.failed` event.
fn event_error(event: &Value) -> (&str, &str) {
    let err = event["response"]
        .get("error")
        .or_else(|| event.get("error"))
        .unwrap_or(event);
    (
        err["code"].as_str().unwrap_or("response_failed"),
        err["message"]
            .as_str()
            .unwrap_or("Upstream response failed."),
    )
}

/// Claude Code compacts a conversation only when it recognizes this wording.
fn client_message(messages: bool, code: &str, message: &str) -> String {
    if messages && code == "context_length_exceeded" {
        format!("prompt is too long: {message}")
    } else {
        message.to_owned()
    }
}

type Upstream = BoxStream<'static, reqwest::Result<bytes::Bytes>>;

struct Rejection {
    status: StatusCode,
    code: String,
    message: String,
}

/// Read up to the first event that shows the response is under way. A refusal
/// that arrives inside a 200 stream, before any work was done, can then still
/// move to another account.
async fn peek(upstream: reqwest::Response) -> Result<Upstream, Rejection> {
    let mut rest = upstream.bytes_stream().boxed();
    let mut seen = Vec::new();
    let mut decoder = SseDecoder::default();
    'read: loop {
        let Ok(Some(chunk)) = tokio::time::timeout(Duration::from_secs(15), rest.next()).await
        else {
            break;
        };
        let failed = chunk.is_err();
        if let Ok(bytes) = &chunk {
            for event in decoder.push(bytes) {
                match event["type"].as_str().unwrap_or("") {
                    "response.created" | "response.in_progress" | "response.queued" => {}
                    "error" | "response.failed" => {
                        let used = event["response"]["usage"].is_object();
                        let (code, message) = event_error(&event);
                        let status = event_status(code);
                        // Only known refusals and outages are worth resending;
                        // an unknown code may fail the same way every time.
                        let resend =
                            matches!(classify(status, code), Kind::Refused(_) | Kind::Unavailable)
                                || matches!(
                                    code,
                                    "server_is_overloaded" | "overloaded" | "server_error"
                                );
                        if !used && resend {
                            return Err(Rejection {
                                status,
                                code: code.to_owned(),
                                message: message.to_owned(),
                            });
                        }
                        seen.push(chunk);
                        break 'read;
                    }
                    _ => {
                        seen.push(chunk);
                        break 'read;
                    }
                }
            }
        }
        seen.push(chunk);
        if failed || decoder.invalid {
            break;
        }
    }
    Ok(stream::iter(seen).chain(rest).boxed())
}

/// The answer when no account can be used: tell the client when to come back
/// without sending anything upstream.
async fn exhausted(state: &AppState, messages: bool, hit_limit: bool) -> Option<Response> {
    let pool = state.pool_status().await;
    let wait = pool
        .retry_at
        .map(|at| ((at - Utc::now()).num_milliseconds().max(0) as u64).div_ceil(1000))
        .unwrap_or(1)
        .max(1);
    let (status, code, message) = match pool.status {
        "limited" => (
            StatusCode::TOO_MANY_REQUESTS,
            "subscription_sharing_usage_limit_exceeded",
            format!(
                "ChatGPT accounts are rate limited. SIWC Hub tries again in {} min.",
                wait.div_ceil(60)
            ),
        ),
        _ if hit_limit => (
            StatusCode::TOO_MANY_REQUESTS,
            "subscription_sharing_usage_limit_exceeded",
            "This ChatGPT account is rate limited.".to_owned(),
        ),
        "ready" => return None,
        "empty" => (
            StatusCode::SERVICE_UNAVAILABLE,
            "no_available_accounts",
            "No ChatGPT account is connected to SIWC Hub.".to_owned(),
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "no_available_accounts",
            if pool.retry_at.is_some() {
                format!(
                    "No ChatGPT account can be used right now. SIWC Hub tries again in {} min.",
                    wait.div_ceil(60)
                )
            } else {
                "Every ChatGPT account needs you to sign in again. Open SIWC Hub, then Accounts, and choose Reconnect.".to_owned()
            },
        ),
    };
    let mut response = error(messages, status, code, &message);
    if status == StatusCode::TOO_MANY_REQUESTS || pool.retry_at.is_some() {
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from(wait));
    }
    Some(response)
}

async fn generate(
    State(state): State<Arc<AppState>>,
    path: MatchedPath,
    headers: HeaderMap,
    request: Result<Json<Value>, JsonRejection>,
) -> Response {
    let endpoint = path.as_str();
    let messages = endpoint == MESSAGES;
    let bad = |msg: &str| error(messages, StatusCode::BAD_REQUEST, "invalid_request", msg);
    let req = match request {
        Ok(Json(req)) if req.is_object() => req,
        Ok(_) => return bad("Expected a JSON object."),
        Err(e) => return error(messages, e.status(), "invalid_request", &e.body_text()),
    };
    // Dropping these silently would lose the conversation they refer to.
    if endpoint == RESPONSES
        && ["previous_response_id", "conversation"]
            .iter()
            .any(|k| !req[*k].is_null())
    {
        return bad("Stored conversations are unavailable. Send the full input instead.");
    }
    let stream = req["stream"].as_bool().unwrap_or(false);
    let include_usage = req["stream_options"]["include_usage"]
        .as_bool()
        .unwrap_or(false);
    let requested = req["model"].as_str().unwrap_or_default().to_string();
    // Clients of the old `functions` field read `function_call` replies.
    let legacy_functions =
        endpoint == CHAT && req["functions"].is_array() && req["tools"].is_null();
    let mut body = match endpoint {
        CHAT => chat::translate(&req),
        MESSAGES => {
            if requested.is_empty() {
                return bad("Missing model.");
            }
            match anthropic::translate(
                &req,
                &requested,
                header(&headers, "x-claude-code-session-id"),
            ) {
                Ok(v) => v,
                Err(msg) => return bad(msg),
            }
        }
        _ => req,
    };
    sanitize(&mut body);
    if endpoint != RESPONSES {
        if let Err(msg) = group_tools(&mut body) {
            return bad(msg);
        }
    }
    let wanted = (!messages).then(|| body["model"].as_str()).flatten();
    let candidates = state
        .select_candidate_accounts(body["prompt_cache_key"].as_str(), wanted)
        .await;
    let url = state.endpoints.responses.clone();
    let mut hit_limit = false;
    let mut last = None;
    'accounts: for id in candidates {
        // Not even a token refresh for an account paused since selection.
        if let Err(limited) = state.can_send(&id).await {
            hit_limit |= limited;
            continue;
        }
        let mut token = match state.ensure_fresh_access_token(&id).await {
            Ok(t) => t,
            Err(e) => {
                let code = match e {
                    TokenError::SignIn => "sign_in_required",
                    TokenError::Temporary => "refresh_unavailable",
                };
                // Never 401: that would tell the client its local key is wrong.
                last = Some(error(
                    messages,
                    StatusCode::SERVICE_UNAVAILABLE,
                    code,
                    &e.to_string(),
                ));
                continue;
            }
        };
        if messages {
            let accounts = state.accounts.read().await;
            let names: Vec<_> = accounts
                .iter()
                .filter(|a| a.id == id)
                .flat_map(|a| &a.models)
                .map(|m| m.slug.as_str())
                .collect();
            body["model"] = json!(anthropic::model_name(&requested, &names));
        }
        let mut reauthorized = false;
        let mut retried = false;
        loop {
            if let Err(limited) = state.can_send(&id).await {
                hit_limit |= limited;
                continue 'accounts;
            }
            let attempt = Attempt::new(
                &state,
                &id,
                endpoint,
                body["model"].as_str().unwrap_or("unknown"),
            );
            let sent = state.http.post(&url).bearer_auth(&token).json(&body).send();
            let result = match tokio::time::timeout(Duration::from_secs(180), sent).await {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(e)) => Err(e.is_connect()),
                Err(_) => Err(false),
            };
            let upstream = match result {
                Ok(r) => r,
                Err(never_sent) => {
                    attempt
                        .record(None, StatusCode::BAD_GATEWAY, Some("connection_error"))
                        .await;
                    last = Some(error(
                        messages,
                        StatusCode::BAD_GATEWAY,
                        "connection_error",
                        "Could not connect to OpenAI.",
                    ));
                    // Once sent, the work may be running: repeating it elsewhere
                    // would spend the tokens twice.
                    if never_sent {
                        continue 'accounts;
                    }
                    break 'accounts;
                }
            };
            let status = upstream.status();
            let rejection = if status.is_success() {
                match peek(upstream).await {
                    Ok(upstream) => {
                        let client_model = if messages {
                            requested.clone()
                        } else {
                            attempt.model.clone()
                        };
                        let mut output = Output::new(endpoint, client_model, stream, include_usage);
                        output.legacy_functions = legacy_functions;
                        if !stream {
                            return attempt.consume(upstream, output, None).await;
                        }
                        let (tx, rx) = mpsc::channel(32);
                        tokio::spawn(async move {
                            attempt.consume(upstream, output, Some(tx)).await;
                        });
                        return (
                            [
                                ("content-type", "text/event-stream; charset=utf-8"),
                                ("cache-control", "no-cache"),
                            ],
                            Body::from_stream(ReceiverStream::new(rx)),
                        )
                            .into_response();
                    }
                    Err(rejection) => (rejection, None),
                }
            } else {
                let raw = upstream.text().await.unwrap_or_default();
                let value: Value = serde_json::from_str(&raw).unwrap_or_default();
                let code = value["error"]["code"]
                    .as_str()
                    .or_else(|| value["code"].as_str())
                    .unwrap_or("upstream_error")
                    .to_owned();
                let message = value["error"]["message"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| raw.chars().take(300).collect());
                let original = value["error"].is_object().then_some(value);
                (
                    Rejection {
                        status,
                        code,
                        message,
                    },
                    original,
                )
            };
            let (
                Rejection {
                    status,
                    code,
                    message,
                },
                original,
            ) = rejection;
            attempt.record(None, status, Some(&code)).await;
            let response = match original {
                Some(value) if !messages => (status, Json(value)).into_response(),
                _ => error(
                    messages,
                    status,
                    &code,
                    &client_message(messages, &code, &message),
                ),
            };
            match classify(status, &code) {
                Kind::Refused(Refusal::RateLimited) => {
                    state
                        .refused(&id, Refusal::RateLimited, attempt.started, &message)
                        .await;
                    hit_limit = true;
                    last = Some(response);
                }
                Kind::Refused(Refusal::Auth) => {
                    // An access token can lapse early; refresh and try once.
                    if !reauthorized {
                        if let Ok(fresh) = state.token(&id, Some(token.clone())).await {
                            token = fresh;
                            reauthorized = true;
                            continue;
                        }
                    } else {
                        state
                            .refused(&id, Refusal::Auth, attempt.started, &message)
                            .await;
                    }
                    last = Some(error(
                        messages,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "sign_in_required",
                        "OpenAI refused this ChatGPT session. Open SIWC Hub.",
                    ));
                }
                Kind::Refused(refusal) => {
                    state.refused(&id, refusal, attempt.started, &message).await;
                    last = Some(response);
                }
                Kind::Forbidden => last = Some(response),
                kind @ (Kind::Unavailable | Kind::Transient) => {
                    if !retried {
                        retried = true;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                    last = Some(response);
                    // Moving a general outage to another account only loses its
                    // prompt cache; let the client retry.
                    if kind == Kind::Transient {
                        break 'accounts;
                    }
                }
                Kind::Other => return response,
            }
            continue 'accounts;
        }
    }
    match exhausted(&state, messages, hit_limit).await {
        Some(response) => response,
        None => last.unwrap_or_else(|| {
            error(
                messages,
                StatusCode::SERVICE_UNAVAILABLE,
                "no_available_accounts",
                "No eligible ChatGPT accounts are ready.",
            )
        }),
    }
}

struct Attempt {
    state: Arc<AppState>,
    id: String,
    endpoint: String,
    model: String,
    started: DateTime<Utc>,
}
type Sender = mpsc::Sender<Result<bytes::Bytes, std::io::Error>>;

/// Counts requests in flight for as long as their attempt lives.
impl Drop for Attempt {
    fn drop(&mut self) {
        self.state.active_requests.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Attempt {
    fn new(state: &Arc<AppState>, id: &str, endpoint: &str, model: &str) -> Self {
        state.active_requests.fetch_add(1, Ordering::Relaxed);
        Self {
            state: state.clone(),
            id: id.to_owned(),
            endpoint: endpoint.to_owned(),
            model: model.to_owned(),
            started: Utc::now(),
        }
    }

    async fn record(&self, usage: Option<&Value>, status: StatusCode, code: Option<&str>) {
        let t = Tokens::parse(usage);
        self.state
            .record_usage(UsageEvent {
                timestamp: Utc::now(),
                account_id: self.id.clone(),
                model: self.model.clone(),
                endpoint: self.endpoint.clone(),
                input_tokens: t.input,
                output_tokens: t.output,
                total_tokens: t.total,
                reasoning_tokens: t.reasoning,
                cached_tokens: t.read.unwrap_or(0),
                cache_read_reported: Some(t.read.is_some()),
                cache_write_tokens: t.written,
                status_code: status.as_u16(),
                error_code: code.map(str::to_owned),
            })
            .await;
    }

    async fn disconnected(&self) -> Response {
        self.record(
            None,
            StatusCode::from_u16(499).unwrap(),
            Some("disconnected"),
        )
        .await;
        ().into_response()
    }

    async fn consume(self, mut bytes: Upstream, mut out: Output, tx: Option<Sender>) -> Response {
        let mut decoder = SseDecoder::default();
        let passthrough = self.endpoint == RESPONSES && tx.is_some();
        let messages = self.endpoint == MESSAGES;
        let mut keepalive =
            tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
        let mut heard = tokio::time::Instant::now();
        // Whether passthrough output ends between two SSE frames.
        let mut boundary = true;
        loop {
            let next = tokio::select! {
                chunk=bytes.next()=>chunk,
                _=async {if let Some(tx)=&tx {tx.closed().await;} else {std::future::pending::<()>().await;}}=>{
                    return self.disconnected().await;
                }
                _=keepalive.tick()=>{
                    if heard.elapsed() >= IDLE_LIMIT { break; }
                    if let Some(tx) = tx.as_ref().filter(|_| boundary) {
                        let ping = if messages {
                            "event: ping\ndata: {\"type\":\"ping\"}\n\n"
                        } else {
                            ": ping\n\n"
                        };
                        if tx.send(Ok(bytes::Bytes::from_static(ping.as_bytes()))).await.is_err() {
                            return self.disconnected().await;
                        }
                    }
                    continue;
                }
            };
            heard = tokio::time::Instant::now();
            let eof = next.is_none();
            let chunk = match next {
                Some(Ok(b)) => b,
                Some(Err(_)) => break,
                None => bytes::Bytes::from_static(b"\n\n"),
            };
            let mut result = None;
            for event in decoder.push(&chunk) {
                let kind = event["type"].as_str().unwrap_or("");
                let response = &event["response"];
                let usage = response.get("usage").or_else(|| event.get("usage"));
                match kind {
                    "response.completed" | "response.incomplete" if response.is_object() => {
                        self.record(usage, StatusCode::OK, None).await;
                        self.state.succeeded(&self.id, self.started).await;
                        result = Some(out.finish(response, kind == "response.incomplete"));
                    }
                    "error" | "response.failed" | "response.cancelled" => {
                        let (code, msg) = event_error(&event);
                        let status = event_status(code);
                        if let Kind::Refused(refusal) = classify(status, code) {
                            self.state
                                .refused(&self.id, refusal, self.started, msg)
                                .await;
                        }
                        self.record(usage, status, Some(code)).await;
                        result = Some(out.fail(status, code, &client_message(messages, code, msg)));
                    }
                    _ => out.event(&event),
                }
                if result.is_some() {
                    break;
                }
            }
            if let Some(sender) = &tx {
                let frame = if passthrough { chunk } else { out.take() };
                if passthrough && !frame.is_empty() {
                    boundary = frame.ends_with(b"\n\n") || frame.ends_with(b"\r\n\r\n");
                }
                if !frame.is_empty() && sender.send(Ok(frame)).await.is_err() && result.is_none() {
                    return self.disconnected().await;
                }
            }
            if let Some(r) = result {
                return r;
            }
            if eof || decoder.invalid {
                break;
            }
        }
        self.record(None, StatusCode::BAD_GATEWAY, Some("incomplete_stream"))
            .await;
        let r = out.fail(
            StatusCode::BAD_GATEWAY,
            "incomplete_stream",
            "Upstream stream ended before completion.",
        );
        if let Some(tx) = tx {
            let mut frame = out.take().to_vec();
            if !boundary {
                // Do not glue the error onto a half-written line.
                frame.splice(0..0, *b"\n\n");
            }
            let _ = tx.send(Ok(frame.into())).await;
        }
        r
    }
}
