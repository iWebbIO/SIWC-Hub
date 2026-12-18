mod anthropic;
mod chat;
mod output;
mod sse;
#[cfg(test)]
mod tests;
mod usage;
use crate::models::{UsageEvent, SIWC_RESOURCE};
use crate::state::AppState;
use axum::{
    body::Body,
    extract::{rejection::JsonRejection, DefaultBodyLimit, MatchedPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use chrono::Utc;
use futures_util::StreamExt;
use output::Output;
use serde_json::{json, Value};
use sse::SseDecoder;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tower_http::cors::CorsLayer;
use usage::{extract_chat_usage, Tokens};
use uuid::Uuid;

const MESSAGES: &str = "/v1/messages";
const CHAT: &str = "/v1/chat/completions";
const RESPONSES: &str = "/v1/responses";

pub async fn start_proxy_server(state: Arc<AppState>) {
    let port = state.config.read().await.proxy_port;
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Failed to bind local proxy: {e}");
            return;
        }
    };
    let app = router(state.clone(), format!("{SIWC_RESOURCE}/responses"));
    state.proxy_running.store(true, Ordering::Relaxed);
    tracing::info!("SIWC Hub listening on http://127.0.0.1:{port}");
    if let Err(e) = axum::serve(listener, app).await {
        tracing::error!("Proxy stopped: {e}");
    }
    state.proxy_running.store(false, Ordering::Relaxed);
}

fn router(state: Arc<AppState>, upstream: String) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route(RESPONSES, post(generate))
        .route(CHAT, post(generate))
        .route(MESSAGES, post(generate))
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(Extension(upstream))
        .layer(CorsLayer::permissive())
        .with_state(state)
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
    !key.is_empty() && (bearer == key || header(headers, "x-api-key") == Some(key))
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let snap = state.snapshot().await;
    Json(json!({"status":"ok","proxy_base_url":snap.proxy_base_url,
        "routing_strategy":snap.routing_strategy,"accounts_total":snap.accounts.len(),
        "accounts_plan_enabled":snap.accounts.iter().filter(|a|a.plan_usage_enabled).count()}))
}

async fn models(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let anthropic = headers.contains_key("anthropic-version") || headers.contains_key("x-api-key");
    if !authorized(&state, &headers).await {
        return unauthorized(anthropic);
    }
    let accounts = state.accounts.read().await;
    let mut seen = std::collections::HashSet::new();
    let now = Utc::now();
    let data: Vec<_> = accounts
        .iter()
        .filter(|a| a.plan_usage_enabled)
        .flat_map(|a| &a.models)
        .filter(|m| seen.insert(&m.slug))
        .map(|m| {
            json!({"id":m.slug,"object":"model","created":now.timestamp(),"owned_by":"openai",
            "type":"model","display_name":m.display_name,"created_at":now.to_rfc3339()})
        })
        .collect();
    Json(
        json!({"object":"list","first_id":data.first().map(|m|&m["id"]),
        "last_id":data.last().map(|m|&m["id"]),"has_more":false,"data":data}),
    )
    .into_response()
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

fn unauthorized(anthropic: bool) -> Response {
    error(
        anthropic,
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "Invalid local SIWC Hub API key.",
    )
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

async fn generate(
    State(state): State<Arc<AppState>>,
    Extension(url): Extension<String>,
    path: MatchedPath,
    headers: HeaderMap,
    request: Result<Json<Value>, JsonRejection>,
) -> Response {
    let endpoint = path.as_str();
    let messages = endpoint == MESSAGES;
    if !authorized(&state, &headers).await {
        return unauthorized(messages);
    }
    let bad = |msg: &str| error(messages, StatusCode::BAD_REQUEST, "invalid_request", msg);
    let req = match request {
        Ok(Json(req)) if req.is_object() => req,
        Ok(_) => return bad("Expected a JSON object."),
        Err(e) => return error(messages, e.status(), "invalid_request", &e.body_text()),
    };
    let stream = req["stream"].as_bool().unwrap_or(false);
    let include_usage = req["stream_options"]["include_usage"]
        .as_bool()
        .unwrap_or(false);
    let requested = req["model"].as_str().unwrap_or_default().to_string();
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
    let candidates = state
        .select_candidate_accounts(body["prompt_cache_key"].as_str())
        .await;
    let mut last = error(
        messages,
        StatusCode::SERVICE_UNAVAILABLE,
        "no_available_accounts",
        "No eligible ChatGPT accounts are ready.",
    );
    for id in candidates {
        let token = match state.ensure_fresh_access_token(&id).await {
            Ok(t) => t,
            Err(_) => {
                last = error(
                    messages,
                    StatusCode::UNAUTHORIZED,
                    "refresh_failed",
                    "Reconnect the ChatGPT account in SIWC Hub.",
                );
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
            anthropic::limit_breakpoints(&mut body);
        }
        let attempt = Attempt {
            state: state.clone(),
            id,
            endpoint: endpoint.to_owned(),
            model: body["model"].as_str().unwrap_or("unknown").to_owned(),
        };
        let upstream = match state
            .http
            .post(&url)
            .bearer_auth(token)
            .json(&body)
            .timeout(std::time::Duration::from_secs(1800))
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => {
                attempt
                    .record(None, StatusCode::BAD_GATEWAY, Some("connection_error"))
                    .await;
                last = error(
                    messages,
                    StatusCode::BAD_GATEWAY,
                    "connection_error",
                    "Could not connect to OpenAI.",
                );
                continue;
            }
        };
        let status = upstream.status();
        if !status.is_success() {
            let raw = upstream.text().await.unwrap_or_default();
            let value: Value = serde_json::from_str(&raw).unwrap_or_default();
            let code = value["error"]["code"]
                .as_str()
                .or_else(|| value["code"].as_str())
                .unwrap_or("upstream_error");
            let message = value["error"]["message"].as_str().unwrap_or(&raw);
            attempt.failed(None, status, code, message).await;
            last = if !messages && value["error"].is_object() {
                (status, Json(value)).into_response()
            } else {
                error(messages, status, code, message)
            };
            if matches!(status.as_u16(), 401 | 403 | 429) {
                continue;
            }
            return last;
        }
        state.clear_cooldown_if_ready(&attempt.id).await;
        let client_model = if messages {
            requested
        } else {
            attempt.model.clone()
        };
        let output = Output::new(endpoint, client_model, stream, include_usage);
        if !stream {
            return attempt.consume(upstream, output, None).await;
        }
        let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(32);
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
    last
}

struct Attempt {
    state: Arc<AppState>,
    id: String,
    endpoint: String,
    model: String,
}
type Sender = mpsc::Sender<Result<bytes::Bytes, std::io::Error>>;

impl Attempt {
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

    async fn failed(&self, usage: Option<&Value>, status: StatusCode, code: &str, msg: &str) {
        if matches!(status.as_u16(), 401 | 403 | 429) {
            self.state
                .mark_account_health(&self.id, status.as_u16(), Some(code), Some(msg.to_owned()))
                .await;
        }
        self.record(usage, status, Some(code)).await;
    }

    async fn consume(
        self,
        upstream: reqwest::Response,
        mut out: Output,
        tx: Option<Sender>,
    ) -> Response {
        let mut bytes = upstream.bytes_stream();
        let mut decoder = SseDecoder::default();
        let passthrough = self.endpoint == RESPONSES && tx.is_some();
        loop {
            let next = tokio::select! {
                chunk=bytes.next()=>chunk,
                _=async {if let Some(tx)=&tx {tx.closed().await;} else {std::future::pending::<()>().await;}}=>{
                    self.record(None,StatusCode::from_u16(499).unwrap(),Some("disconnected")).await;
                    return ().into_response();
                }
            };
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
                        result = Some(out.finish(response, kind == "response.incomplete"));
                    }
                    "error" | "response.failed" | "response.cancelled" => {
                        let err = response
                            .get("error")
                            .or_else(|| event.get("error"))
                            .unwrap_or(&event);
                        let code = err["code"].as_str().unwrap_or("response_failed");
                        let msg = err["message"]
                            .as_str()
                            .unwrap_or("Upstream response failed.");
                        let status = match code {
                            "subscription_sharing_usage_limit_exceeded" | "rate_limit_exceeded" => {
                                StatusCode::TOO_MANY_REQUESTS
                            }
                            "subscription_sharing_usage_unavailable" => {
                                StatusCode::SERVICE_UNAVAILABLE
                            }
                            "context_length_exceeded" | "invalid_request_error" => {
                                StatusCode::BAD_REQUEST
                            }
                            _ => StatusCode::BAD_GATEWAY,
                        };
                        self.failed(usage, status, code, msg).await;
                        result = Some(out.fail(status, code, msg));
                    }
                    _ => out.event(&event),
                }
                if result.is_some() {
                    break;
                }
            }
            if let Some(sender) = &tx {
                let frame = if passthrough { chunk } else { out.take() };
                if !frame.is_empty() && sender.send(Ok(frame)).await.is_err() && result.is_none() {
                    self.record(
                        None,
                        StatusCode::from_u16(499).unwrap(),
                        Some("disconnected"),
                    )
                    .await;
                    return ().into_response();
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
            let _ = tx.send(Ok(out.take())).await;
        }
        r
    }
}
