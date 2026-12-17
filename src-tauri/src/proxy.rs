use crate::models::{UsageEvent, SIWC_RESOURCE};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tower_http::cors::{Any, CorsLayer};
use uuid::Uuid;

/// Fields rejected by the SIWC-OSS Responses API preview contract.
const UNSUPPORTED_RESPONSES_FIELDS: &[&str] = &[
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
];

pub async fn start_proxy_server(state: Arc<AppState>) {
    let port = state.config.read().await.proxy_port;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/v1/models", get(list_models_handler))
        .route("/v1/responses", post(responses_handler))
        .route("/v1/chat/completions", post(chat_completions_handler))
        .layer(cors)
        .with_state(state.clone());

    match TcpListener::bind(addr).await {
        Ok(listener) => {
            state.proxy_running.store(true, Ordering::Relaxed);
            tracing::info!("SIWC Hub local OpenAI-compatible proxy listening on http://{}", addr);
            if let Err(e) = axum::serve(listener, app).await {
                tracing::error!("Proxy server stopped: {}", e);
                state.proxy_running.store(false, Ordering::Relaxed);
            }
        }
        Err(e) => {
            tracing::error!("Failed to bind local proxy on {}: {}", addr, e);
            state.proxy_running.store(false, Ordering::Relaxed);
        }
    }
}

async fn check_local_auth(state: &AppState, headers: &HeaderMap) -> bool {
    let expected = state.config.read().await.proxy_api_key.clone();
    let Some(raw) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let provided = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw)
        .trim();
    provided == expected
}

fn openai_error(status: StatusCode, err_type: &str, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": err_type,
                "code": code,
            }
        })),
    )
        .into_response()
}

async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let snap = state.snapshot().await;
    let ready = snap
        .accounts
        .iter()
        .filter(|a| a.plan_usage_enabled)
        .count();
    Json(json!({
        "status": "ok",
        "proxy_base_url": snap.proxy_base_url,
        "routing_strategy": snap.routing_strategy,
        "accounts_total": snap.accounts.len(),
        "accounts_plan_enabled": ready,
    }))
}

async fn list_models_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !check_local_auth(&state, &headers).await {
        return openai_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid local SIWC Hub API key.",
        );
    }

    let accounts = state.accounts.read().await.clone();
    let mut seen = HashSet::new();
    let mut data = Vec::new();
    let created = Utc::now().timestamp();

    for acc in accounts {
        if !acc.plan_usage_enabled {
            continue;
        }
        for m in acc.models {
            if seen.insert(m.slug.clone()) {
                data.push(json!({
                    "id": m.slug,
                    "object": "model",
                    "created": created,
                    "owned_by": "openai",
                    "display_name": m.display_name,
                }));
            }
        }
    }

    Json(json!({
        "object": "list",
        "data": data,
    }))
    .into_response()
}

/// Sanitizes a Responses API payload to comply with SIWC-OSS preview constraints:
/// - Forces store: false and stream: true upstream.
/// - Strips unsupported preview fields.
/// - Rewrites explicit role:"system" input items to role:"developer".
fn sanitize_responses_body(mut body: Value) -> Value {
    if let Some(obj) = body.as_object_mut() {
        for field in UNSUPPORTED_RESPONSES_FIELDS {
            obj.remove(*field);
        }
        obj.insert("store".to_string(), Value::Bool(false));
        obj.insert("stream".to_string(), Value::Bool(true));

        if let Some(input) = obj.get_mut("input") {
            if let Some(text) = input.as_str() {
                *input = json!([{ "role": "user", "content": text }]);
            } else if let Some(arr) = input.as_array_mut() {
                for item in arr.iter_mut() {
                    if let Some(item_obj) = item.as_object_mut() {
                        if item_obj.get("role").and_then(|r| r.as_str()) == Some("system") {
                            item_obj.insert("role".to_string(), Value::String("developer".to_string()));
                        }
                    }
                }
            }
        }
    }
    body
}

async fn responses_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(raw_body): Json<Value>,
) -> Response {
    if !check_local_auth(&state, &headers).await {
        return openai_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid local SIWC Hub API key.",
        );
    }

    let client_wants_stream = raw_body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let model = raw_body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let upstream_body = sanitize_responses_body(raw_body);

    let candidates = state.select_candidate_accounts().await;
    if candidates.is_empty() {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "siwc_pool_error",
            "no_available_accounts",
            "No eligible ChatGPT accounts with plan usage enabled are currently ready.",
        );
    }

    let mut last_err: Option<(StatusCode, String)> = None;

    for account_id in candidates {
        let access_token = match state.ensure_fresh_access_token(&account_id).await {
            Ok(t) => t,
            Err(e) => {
                last_err = Some((StatusCode::UNAUTHORIZED, e.to_string()));
                continue;
            }
        };

        let upstream = match state
            .http
            .post(format!("{}/responses", SIWC_RESOURCE))
            .bearer_auth(&access_token)
            .json(&upstream_body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = Some((StatusCode::BAD_GATEWAY, e.to_string()));
                continue;
            }
        };

        let status = upstream.status();
        if !status.is_success() {
            let text = upstream.text().await.unwrap_or_default();
            let err_code = extract_error_code(&text);
            state
                .mark_account_health(&account_id, status.as_u16(), err_code.as_deref(), Some(text.clone()))
                .await;
            state
                .record_usage(UsageEvent {
                    timestamp: Utc::now(),
                    account_id: account_id.clone(),
                    model: model.clone(),
                    endpoint: "/v1/responses".to_string(),
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: 0,
                    reasoning_tokens: 0,
                    total_tokens: 0,
                    status_code: status.as_u16(),
                    error_code: err_code,
                })
                .await;

            // Failover on 429 / 401 / 403
            if matches!(status.as_u16(), 401 | 403 | 429) {
                last_err = Some((
                    StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                    text,
                ));
                continue;
            }
            return (
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                [("content-type", "application/json")],
                text,
            )
                .into_response();
        }

        state.clear_cooldown_if_ready(&account_id).await;

        if client_wants_stream {
            return stream_responses_passthrough(state, account_id, model, upstream);
        } else {
            return collect_responses_non_stream(state, account_id, model, upstream).await;
        }
    }

    let (status, msg) = last_err.unwrap_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "All candidate accounts failed.".to_string(),
    ));
    openai_error(status, "siwc_upstream_error", "all_accounts_failed", &msg)
}

fn stream_responses_passthrough(
    state: Arc<AppState>,
    account_id: String,
    model: String,
    upstream: reqwest::Response,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);

    tokio::spawn(async move {
        let mut byte_stream = upstream.bytes_stream();
        let mut sse_buf = String::new();
        let mut recorded = false;

        while let Some(chunk) = byte_stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if let Ok(s) = std::str::from_utf8(&bytes) {
                        sse_buf.push_str(s);
                        while let Some(pos) = sse_buf.find("\n\n") {
                            let frame = sse_buf[..pos].to_string();
                            sse_buf.drain(..pos + 2);
                            if let Some(ev) = parse_sse_json(&frame) {
                                if handle_terminal_event(
                                    &state,
                                    &account_id,
                                    &model,
                                    "/v1/responses",
                                    &ev,
                                )
                                .await
                                {
                                    recorded = true;
                                }
                            }
                        }
                    }
                    if tx.send(Ok(bytes)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx
                        .send(Err(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))
                        .await;
                    break;
                }
            }
        }

        if !recorded {
            state
                .record_usage(UsageEvent {
                    timestamp: Utc::now(),
                    account_id,
                    model,
                    endpoint: "/v1/responses".to_string(),
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: 0,
                    reasoning_tokens: 0,
                    total_tokens: 0,
                    status_code: 200,
                    error_code: None,
                })
                .await;
        }
    });

    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    resp.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    resp
}

async fn collect_responses_non_stream(
    state: Arc<AppState>,
    account_id: String,
    model: String,
    upstream: reqwest::Response,
) -> Response {
    let mut byte_stream = upstream.bytes_stream();
    let mut sse_buf = String::new();
    let mut final_response: Option<Value> = None;
    let mut failed_error: Option<(u16, String, String)> = None;

    while let Some(chunk) = byte_stream.next().await {
        let Ok(bytes) = chunk else {
            return openai_error(
                StatusCode::BAD_GATEWAY,
                "upstream_stream_error",
                "stream_interrupted",
                "Upstream stream was interrupted before completion.",
            );
        };
        if let Ok(s) = std::str::from_utf8(&bytes) {
            sse_buf.push_str(s);
            while let Some(pos) = sse_buf.find("\n\n") {
                let frame = sse_buf[..pos].to_string();
                sse_buf.drain(..pos + 2);
                if let Some(ev) = parse_sse_json(&frame) {
                    match ev.get("type").and_then(|t| t.as_str()) {
                        Some("response.completed") => {
                            handle_terminal_event(&state, &account_id, &model, "/v1/responses", &ev)
                                .await;
                            final_response = ev.get("response").cloned();
                        }
                        Some("response.failed") => {
                            handle_terminal_event(&state, &account_id, &model, "/v1/responses", &ev)
                                .await;
                            let code = ev
                                .pointer("/response/error/code")
                                .and_then(|v| v.as_str())
                                .unwrap_or("response_failed")
                                .to_string();
                            let msg = ev
                                .pointer("/response/error/message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("Response failed")
                                .to_string();
                            let status = if code == "subscription_sharing_usage_limit_exceeded" {
                                429
                            } else {
                                502
                            };
                            failed_error = Some((status, code, msg));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    if let Some((status, code, msg)) = failed_error {
        return openai_error(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            "siwc_response_failed",
            &code,
            &msg,
        );
    }

    match final_response {
        Some(val) => Json(val).into_response(),
        None => openai_error(
            StatusCode::BAD_GATEWAY,
            "upstream_stream_error",
            "incomplete_stream",
            "Stream ended without response.completed.",
        ),
    }
}

/// Translates standard OpenAI Chat Completions requests to SIWC-OSS Responses API calls.
async fn chat_completions_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    if !check_local_auth(&state, &headers).await {
        return openai_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid local SIWC Hub API key.",
        );
    }

    let model = req
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("gpt-6.2-sol")
        .to_string();
    let wants_stream = req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);

    let (instructions, input_items) = translate_chat_messages(&req);
    let mut payload = Map::new();
    payload.insert("model".to_string(), Value::String(model.clone()));
    payload.insert("input".to_string(), Value::Array(input_items));
    payload.insert("store".to_string(), Value::Bool(false));
    payload.insert("stream".to_string(), Value::Bool(true));

    if let Some(inst) = instructions {
        payload.insert("instructions".to_string(), Value::String(inst));
    }

    // Translate standard function tools from Chat Completions to Responses API shape.
    if let Some(tools) = req.get("tools").and_then(|t| t.as_array()) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                if t.get("type").and_then(|v| v.as_str()) == Some("function") {
                    let f = t.get("function")?;
                    Some(json!({
                        "type": "function",
                        "name": f.get("name")?,
                        "description": f.get("description").cloned().unwrap_or(Value::Null),
                        "parameters": f.get("parameters").cloned().unwrap_or_else(|| json!({})),
                    }))
                } else {
                    None
                }
            })
            .collect();
        if !converted.is_empty() {
            payload.insert("tools".to_string(), Value::Array(converted));
        }
    }

    let upstream_body = Value::Object(payload);
    let candidates = state.select_candidate_accounts().await;
    if candidates.is_empty() {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "siwc_pool_error",
            "no_available_accounts",
            "No eligible ChatGPT accounts with plan usage enabled are currently ready.",
        );
    }

    let mut last_err: Option<(StatusCode, String)> = None;

    for account_id in candidates {
        let access_token = match state.ensure_fresh_access_token(&account_id).await {
            Ok(t) => t,
            Err(e) => {
                last_err = Some((StatusCode::UNAUTHORIZED, e.to_string()));
                continue;
            }
        };

        let upstream = match state
            .http
            .post(format!("{}/responses", SIWC_RESOURCE))
            .bearer_auth(&access_token)
            .json(&upstream_body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = Some((StatusCode::BAD_GATEWAY, e.to_string()));
                continue;
            }
        };

        let status = upstream.status();
        if !status.is_success() {
            let text = upstream.text().await.unwrap_or_default();
            let err_code = extract_error_code(&text);
            state
                .mark_account_health(&account_id, status.as_u16(), err_code.as_deref(), Some(text.clone()))
                .await;
            state
                .record_usage(UsageEvent {
                    timestamp: Utc::now(),
                    account_id: account_id.clone(),
                    model: model.clone(),
                    endpoint: "/v1/chat/completions".to_string(),
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: 0,
                    reasoning_tokens: 0,
                    total_tokens: 0,
                    status_code: status.as_u16(),
                    error_code: err_code,
                })
                .await;

            if matches!(status.as_u16(), 401 | 403 | 429) {
                last_err = Some((
                    StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                    text,
                ));
                continue;
            }
            return openai_error(
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                "siwc_upstream_error",
                "upstream_rejected",
                &text,
            );
        }

        state.clear_cooldown_if_ready(&account_id).await;

        if wants_stream {
            return stream_chat_completion_translated(state, account_id, model, upstream);
        } else {
            return collect_chat_completion_translated(state, account_id, model, upstream).await;
        }
    }

    let (status, msg) = last_err.unwrap_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "All candidate accounts failed.".to_string(),
    ));
    openai_error(status, "siwc_upstream_error", "all_accounts_failed", &msg)
}

fn translate_chat_messages(req: &Value) -> (Option<String>, Vec<Value>) {
    let mut system_parts = Vec::new();
    let mut input_items = Vec::new();

    if let Some(messages) = req.get("messages").and_then(|m| m.as_array()) {
        for msg in messages {
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            match role {
                "system" => {
                    if let Some(text) = extract_message_text(msg.get("content")) {
                        system_parts.push(text);
                    }
                }
                "tool" => {
                    let call_id = msg
                        .get("tool_call_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let output = extract_message_text(msg.get("content")).unwrap_or_default();
                    input_items.push(json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": output,
                    }));
                }
                "assistant" => {
                    if let Some(text) = extract_message_text(msg.get("content")) {
                        if !text.is_empty() {
                            input_items.push(json!({
                                "role": "assistant",
                                "content": text,
                            }));
                        }
                    }
                    if let Some(tool_calls) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in tool_calls {
                            let call_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let name = tc
                                .pointer("/function/name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let args = tc
                                .pointer("/function/arguments")
                                .and_then(|v| v.as_str())
                                .unwrap_or("{}");
                            input_items.push(json!({
                                "type": "function_call",
                                "call_id": call_id,
                                "name": name,
                                "arguments": args,
                            }));
                        }
                    }
                }
                other => {
                    let mapped_role = if other == "developer" { "developer" } else { "user" };
                    let content = msg.get("content").cloned().unwrap_or(Value::String(String::new()));
                    input_items.push(json!({
                        "role": mapped_role,
                        "content": content,
                    }));
                }
            }
        }
    }

    let instructions = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };
    (instructions, input_items)
}

fn extract_message_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect();
            Some(texts.join("\n"))
        }
        _ => None,
    }
}

fn stream_chat_completion_translated(
    state: Arc<AppState>,
    account_id: String,
    model: String,
    upstream: reqwest::Response,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let completion_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let created = Utc::now().timestamp();

    tokio::spawn(async move {
        let mut byte_stream = upstream.bytes_stream();
        let mut sse_buf = String::new();
        let mut sent_role = false;

        while let Some(chunk) = byte_stream.next().await {
            let Ok(bytes) = chunk else {
                break;
            };
            let Ok(s) = std::str::from_utf8(&bytes) else {
                continue;
            };
            sse_buf.push_str(s);
            while let Some(pos) = sse_buf.find("\n\n") {
                let frame = sse_buf[..pos].to_string();
                sse_buf.drain(..pos + 2);
                let Some(ev) = parse_sse_json(&frame) else {
                    continue;
                };
                match ev.get("type").and_then(|t| t.as_str()) {
                    Some("response.output_text.delta") => {
                        if let Some(delta) = ev.get("delta").and_then(|d| d.as_str()) {
                            let mut delta_obj = Map::new();
                            if !sent_role {
                                delta_obj
                                    .insert("role".to_string(), Value::String("assistant".to_string()));
                                sent_role = true;
                            }
                            delta_obj.insert("content".to_string(), Value::String(delta.to_string()));
                            let chunk_json = json!({
                                "id": completion_id,
                                "object": "chat.completion.chunk",
                                "created": created,
                                "model": model,
                                "choices": [{
                                    "index": 0,
                                    "delta": Value::Object(delta_obj),
                                    "finish_reason": Value::Null,
                                }],
                            });
                            let line = format!("data: {}\n\n", chunk_json);
                            if tx.send(Ok(Bytes::from(line))).await.is_err() {
                                return;
                            }
                        }
                    }
                    Some("response.completed") => {
                        handle_terminal_event(
                            &state,
                            &account_id,
                            &model,
                            "/v1/chat/completions",
                            &ev,
                        )
                        .await;
                        let usage = extract_chat_usage(ev.pointer("/response/usage"));
                        let done_chunk = json!({
                            "id": completion_id,
                            "object": "chat.completion.chunk",
                            "created": created,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "delta": {},
                                "finish_reason": "stop",
                            }],
                            "usage": usage,
                        });
                        let _ = tx
                            .send(Ok(Bytes::from(format!("data: {}\n\ndata: [DONE]\n\n", done_chunk))))
                            .await;
                        return;
                    }
                    Some("response.failed") => {
                        handle_terminal_event(
                            &state,
                            &account_id,
                            &model,
                            "/v1/chat/completions",
                            &ev,
                        )
                        .await;
                        let _ = tx.send(Ok(Bytes::from("data: [DONE]\n\n"))).await;
                        return;
                    }
                    _ => {}
                }
            }
        }
        let _ = tx.send(Ok(Bytes::from("data: [DONE]\n\n"))).await;
    });

    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    resp.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    resp
}

async fn collect_chat_completion_translated(
    state: Arc<AppState>,
    account_id: String,
    model: String,
    upstream: reqwest::Response,
) -> Response {
    let mut byte_stream = upstream.bytes_stream();
    let mut sse_buf = String::new();
    let mut text_out = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut usage_val = json!({ "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 });
    let mut completed = false;

    while let Some(chunk) = byte_stream.next().await {
        let Ok(bytes) = chunk else {
            return openai_error(
                StatusCode::BAD_GATEWAY,
                "upstream_stream_error",
                "stream_interrupted",
                "Upstream stream interrupted.",
            );
        };
        let Ok(s) = std::str::from_utf8(&bytes) else {
            continue;
        };
        sse_buf.push_str(s);
        while let Some(pos) = sse_buf.find("\n\n") {
            let frame = sse_buf[..pos].to_string();
            sse_buf.drain(..pos + 2);
            let Some(ev) = parse_sse_json(&frame) else {
                continue;
            };
            match ev.get("type").and_then(|t| t.as_str()) {
                Some("response.output_text.delta") => {
                    if let Some(d) = ev.get("delta").and_then(|v| v.as_str()) {
                        text_out.push_str(d);
                    }
                }
                Some("response.completed") => {
                    completed = true;
                    handle_terminal_event(
                        &state,
                        &account_id,
                        &model,
                        "/v1/chat/completions",
                        &ev,
                    )
                    .await;
                    usage_val = extract_chat_usage(ev.pointer("/response/usage"));
                    if let Some(outputs) = ev.pointer("/response/output").and_then(|v| v.as_array()) {
                        for item in outputs {
                            if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                                tool_calls.push(json!({
                                    "id": item.get("call_id").cloned().unwrap_or_else(|| json!(Uuid::new_v4().to_string())),
                                    "type": "function",
                                    "function": {
                                        "name": item.get("name").cloned().unwrap_or_else(|| json!("")),
                                        "arguments": item.get("arguments").cloned().unwrap_or_else(|| json!("{}")),
                                    }
                                }));
                            }
                        }
                    }
                }
                Some("response.failed") => {
                    handle_terminal_event(
                        &state,
                        &account_id,
                        &model,
                        "/v1/chat/completions",
                        &ev,
                    )
                    .await;
                    let code = ev
                        .pointer("/response/error/code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("response_failed");
                    let msg = ev
                        .pointer("/response/error/message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Response failed");
                    let status = if code == "subscription_sharing_usage_limit_exceeded" {
                        StatusCode::TOO_MANY_REQUESTS
                    } else {
                        StatusCode::BAD_GATEWAY
                    };
                    return openai_error(status, "siwc_response_failed", code, msg);
                }
                _ => {}
            }
        }
    }

    if !completed {
        return openai_error(
            StatusCode::BAD_GATEWAY,
            "upstream_stream_error",
            "incomplete_stream",
            "Stream ended without response.completed.",
        );
    }

    let mut message = json!({
        "role": "assistant",
        "content": if text_out.is_empty() && !tool_calls.is_empty() { Value::Null } else { Value::String(text_out) },
    });
    let finish_reason = if !tool_calls.is_empty() {
        message
            .as_object_mut()
            .unwrap()
            .insert("tool_calls".to_string(), Value::Array(tool_calls));
        "tool_calls"
    } else {
        "stop"
    };

    Json(json!({
        "id": format!("chatcmpl-{}", Uuid::new_v4().simple()),
        "object": "chat.completion",
        "created": Utc::now().timestamp(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }],
        "usage": usage_val,
    }))
    .into_response()
}

fn parse_sse_json(frame: &str) -> Option<Value> {
    let mut data_lines = Vec::new();
    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim());
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let joined = data_lines.join("\n");
    if joined == "[DONE]" {
        return None;
    }
    serde_json::from_str(&joined).ok()
}

fn extract_error_code(body: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body).ok()?;
    val.pointer("/error/code")
        .and_then(|v| v.as_str())
        .map(String::from)
}

fn extract_chat_usage(usage: Option<&Value>) -> Value {
    let input = usage
        .and_then(|u| u.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output = usage
        .and_then(|u| u.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total = usage
        .and_then(|u| u.get("total_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(input + output);
    json!({
        "prompt_tokens": input,
        "completion_tokens": output,
        "total_tokens": total,
    })
}

async fn handle_terminal_event(
    state: &AppState,
    account_id: &str,
    model: &str,
    endpoint: &str,
    ev: &Value,
) -> bool {
    match ev.get("type").and_then(|t| t.as_str()) {
        Some("response.completed") => {
            let usage = ev.pointer("/response/usage");
            let input_tokens = usage
                .and_then(|u| u.get("input_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let output_tokens = usage
                .and_then(|u| u.get("output_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let cached_tokens = usage
                .and_then(|u| u.pointer("/input_tokens_details/cached_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let reasoning_tokens = usage
                .and_then(|u| u.pointer("/output_tokens_details/reasoning_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let total_tokens = usage
                .and_then(|u| u.get("total_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(input_tokens + output_tokens);

            state
                .record_usage(UsageEvent {
                    timestamp: Utc::now(),
                    account_id: account_id.to_string(),
                    model: model.to_string(),
                    endpoint: endpoint.to_string(),
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    reasoning_tokens,
                    total_tokens,
                    status_code: 200,
                    error_code: None,
                })
                .await;
            true
        }
        Some("response.failed") => {
            let code = ev
                .pointer("/response/error/code")
                .and_then(|v| v.as_str())
                .map(String::from);
            let msg = ev
                .pointer("/response/error/message")
                .and_then(|v| v.as_str())
                .map(String::from);
            let status_code = if code.as_deref() == Some("subscription_sharing_usage_limit_exceeded")
            {
                429
            } else {
                502
            };
            state
                .mark_account_health(account_id, status_code, code.as_deref(), msg)
                .await;
            state
                .record_usage(UsageEvent {
                    timestamp: Utc::now(),
                    account_id: account_id.to_string(),
                    model: model.to_string(),
                    endpoint: endpoint.to_string(),
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: 0,
                    reasoning_tokens: 0,
                    total_tokens: 0,
                    status_code,
                    error_code: code,
                })
                .await;
            true
        }
        _ => false,
    }
}
