use super::*;
use crate::models::{AccountHealth, RoutingStrategy};
use crate::state::{Endpoints, TokenError};
use crate::storage::Store;
use axum::http::{HeaderMap, StatusCode};
use uuid::Uuid;

struct Fixture {
    dir: std::path::PathBuf,
    state: Arc<AppState>,
    url: String,
    key: String,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.servers {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    )
}

async fn fixture(upstream: Router) -> Fixture {
    let dir = std::env::temp_dir().join(format!("siwc-test-{}", Uuid::new_v4()));
    let (base, up) = serve(upstream).await;
    let endpoints = Endpoints {
        responses: format!("{base}/responses"),
        models: format!("{base}/models"),
        token: format!("{base}/token"),
        revoke: format!("{base}/revoke"),
    };
    let state = AppState::for_test(Store::isolated(dir.clone()), endpoints).unwrap();
    let now = Utc::now();
    for id in ["a", "b"] {
        let acc = serde_json::from_value(json!({
            "id":id,"client_id":id,"issuer":"test","subject":"test","email":"test@example.org",
            "id_token":"","access_token":format!("fixture-{id}"),"token_type":"Bearer",
            "refresh_token":format!("refresh-{id}"),
            "expires_at":now+chrono::Duration::hours(1),"scopes":[],"health":"ready",
            "plan_usage_enabled":true,"models":[{"slug":"gpt-test","display_name":"test"}],
            "created_at":now,"updated_at":now
        }))
        .unwrap();
        state.accounts.write().await.push(acc);
    }
    let key = state.config.read().await.proxy_api_key.clone();
    let (url, local) = serve(router(state.clone())).await;
    Fixture {
        dir,
        state,
        key,
        url,
        servers: vec![up, local],
    }
}

fn frames(events: &[Value]) -> String {
    events
        .iter()
        .map(|v| format!("data: {v}\r\n\r\n"))
        .collect()
}

fn tool_events(path: &str) -> String {
    let item = json!({"type":"function_call","call_id":"call_1","name":"Read","arguments":json!({"file_path":path}).to_string()});
    let done = json!({"type":"response.completed","response":{"output":[item],"usage":usage()}});
    frames(&[
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        done.clone(),
        done,
    ])
}

#[tokio::test]
async fn messages_routes_tools_and_records_only_one_terminal_event() {
    let f = fixture(Router::new().route(
        "/responses",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["model"], "gpt-test");
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            assert!(body["prompt_cache_key"].is_string());
            tool_events("file")
        }),
    ))
    .await;
    let client = reqwest::Client::new();
    let req = |stream| {
        client
            .post(format!("{}/v1/messages?beta=true", f.url))
            .header("x-claude-code-session-id", "s")
            .json(
                &json!({"model":"claude-sonnet-4-6","stream":stream,"max_tokens":1024,
            "messages":[{"role":"user","content":"read"}]}),
            )
    };
    assert_eq!(req(false).send().await.unwrap().status(), 401);
    let message = req(false)
        .header("x-api-key", &f.key)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(message["stop_reason"], "tool_use");
    assert_eq!(message["content"][0]["input"]["file_path"], "file");
    assert_eq!(message["usage"]["cache_read_input_tokens"], 4000);
    let stream = req(true)
        .bearer_auth(&f.key)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let events = SseDecoder::default().push(stream.as_bytes());
    let types: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop"
        ]
    );
    assert_eq!(events[1]["content_block"]["id"], "call_1");
    assert_eq!(events[2]["delta"]["type"], "input_json_delta");
    assert_eq!(events[4]["usage"]["input_tokens"], 1000);
    let w = f.state.snapshot().await.total_usage_5h;
    assert_eq!(
        (w.requests, w.cached_tokens, w.total_tokens),
        (2, 8000, 24064)
    );
}

#[tokio::test]
async fn incomplete_and_interrupted_streams_have_distinct_accounting() {
    let f=fixture(Router::new().route("/responses",post(|Json(body):Json<Value>|async move {
        if body["model"]=="broken" {return String::new();}
        frames(&[json!({"type":"response.output_text.delta","delta":"partial"}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","usage":usage(),
                "output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]}})])
    }))).await;
    for endpoint in ["responses", "chat/completions", "messages"] {
        for stream in [true, false] {
            let r=reqwest::Client::new().post(format!("{}/v1/{endpoint}",f.url)).bearer_auth(&f.key)
                .json(&json!({"model":"gpt-test","stream":stream,"messages":[{"role":"user","content":"hi"}]}))
                .send().await.unwrap();
            assert_eq!(r.status(), 200);
            let text = r.text().await.unwrap();
            assert!(text.contains("4000"), "{text}");
            if endpoint != "responses" {
                assert_eq!(text.matches("partial").count(), 1);
            }
        }
    }
    let broken = reqwest::Client::new()
        .post(format!("{}/v1/messages", f.url))
        .bearer_auth(&f.key)
        .json(&json!({"model":"broken","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(broken.status(), 502);
    let total = f.state.snapshot().await.total_usage_7d;
    assert_eq!(
        (total.requests, total.errors, total.cached_tokens),
        (7, 1, 24000)
    );
}

#[tokio::test]
async fn affinity_respects_cooldown_and_failover() {
    let f = fixture(Router::new()).await;
    f.state.config.write().await.cache_affinity = true;
    let first = f.state.select_candidate_accounts(Some("s"), None).await;
    assert_eq!(first.len(), 2);
    assert_eq!(
        first,
        f.state.select_candidate_accounts(Some("s"), None).await
    );
    f.state
        .refused(&first[0], Refusal::RateLimited, Utc::now(), "limit")
        .await;
    assert_eq!(
        f.state.select_candidate_accounts(Some("s"), None).await,
        first[1..]
    );
    end_pause(&f, &first[0]).await;
    f.state.config.write().await.auto_failover = false;
    assert_eq!(
        f.state.select_candidate_accounts(Some("s"), None).await,
        first[..1]
    );
}

/// Move an account's pause into the past, as an hour passing would.
async fn end_pause(f: &Fixture, id: &str) {
    let mut accounts = f.state.accounts.write().await;
    let account = accounts.iter_mut().find(|a| a.id == id).unwrap();
    let past = Some(Utc::now() - chrono::Duration::seconds(1));
    account.cooldown_until = past;
    account.limited_until = past;
}

#[tokio::test]
async fn clearing_metrics_resets_memory_and_journal_then_counts_new_use() {
    let f = fixture(Router::new()).await;
    let event = UsageEvent {
        timestamp: Utc::now(),
        account_id: "a".into(),
        model: "gpt-test".into(),
        endpoint: "/v1/messages".into(),
        input_tokens: 1000,
        output_tokens: 10,
        cached_tokens: 400,
        cache_read_reported: Some(true),
        cache_write_tokens: Some(100),
        reasoning_tokens: 3,
        total_tokens: 1010,
        status_code: 200,
        error_code: None,
    };
    f.state.record_usage(event.clone()).await;
    assert_eq!(f.state.snapshot().await.total_usage_5h.total_tokens, 1010);
    assert_eq!(
        f.state
            .snapshot()
            .await
            .accounts
            .iter()
            .find(|a| a.id == "a")
            .unwrap()
            .usage
            .all_time
            .requests,
        1
    );

    f.state.clear_usage_metrics().await.unwrap();
    let snapshot = f.state.snapshot().await;
    assert_eq!(snapshot.total_usage_5h.total_tokens, 0);
    assert_eq!(snapshot.total_usage_5h.requests, 0);
    assert_eq!(snapshot.total_usage_7d.total_tokens, 0);
    assert_eq!(snapshot.total_usage_7d.cached_tokens, 0);
    let account = snapshot.accounts.iter().find(|a| a.id == "a").unwrap();
    assert_eq!(account.usage.all_time.total_tokens, 0);
    assert_eq!(account.usage.window_5h.requests, 0);
    assert_eq!(account.usage.window_7d.requests, 0);
    assert!(account.usage.by_model.is_empty());
    assert_eq!(account.usage.last_request_at, None);
    assert_eq!(f.state.accounts.read().await.len(), 2);
    assert!(!f.state.config.read().await.proxy_api_key.is_empty());

    let mut reloaded = f.state.store.load_usage().unwrap();
    assert!(reloaded.summaries(Utc::now()).is_empty());

    let mut next = event;
    next.input_tokens = 25;
    next.output_tokens = 5;
    next.cached_tokens = 0;
    next.cache_write_tokens = Some(0);
    next.reasoning_tokens = 0;
    next.total_tokens = 30;
    f.state.record_usage(next).await;
    let snapshot = f.state.snapshot().await;
    assert_eq!(snapshot.total_usage_5h.total_tokens, 30);
    assert_eq!(snapshot.total_usage_7d.requests, 1);
    let mut reloaded = f.state.store.load_usage().unwrap();
    assert_eq!(
        reloaded.summaries(Utc::now())["a"].all_time.cached_tokens,
        0
    );
    assert_eq!(reloaded.summaries(Utc::now())["a"].all_time.requests, 1);
}

#[tokio::test]
async fn failed_response_preserves_usage_and_reports_temporary_outage() {
    let f = fixture(Router::new().route(
        "/responses",
        post(|| async {
            frames(&[json!({"type":"response.failed","response":{"error":{
            "code":"subscription_sharing_usage_unavailable","message":"Try later"
        },"usage":usage()}})])
        }),
    ))
    .await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/messages", f.url))
        .bearer_auth(&f.key)
        .json(&json!({"model":"gpt-test","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 503);
    let body = r.json::<Value>().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["message"], "Try later");
    let w = f.state.snapshot().await.total_usage_5h;
    assert_eq!((w.errors, w.cached_tokens, w.rate_limit_hits), (1, 4000, 0));
    assert_eq!(f.state.select_candidate_accounts(None, None).await.len(), 2);
}

#[tokio::test]
async fn concurrent_chat_streams_keep_exact_journal_totals_and_tool_usage() {
    let f =
        fixture(Router::new().route("/responses", post(|| async { tool_events("file") }))).await;
    let client = reqwest::Client::new();
    let requests =
        (0..12).map(|_| {
            let req=client.post(format!("{}/v1/chat/completions",f.url)).bearer_auth(&f.key)
            .json(&json!({"model":"gpt-test","stream":true,"stream_options":{"include_usage":true},
                "messages":[{"role":"user","content":"hi"}]}));
            async move {
                let r = req.send().await.unwrap().text().await.unwrap();
                let events = SseDecoder::default().push(r.as_bytes());
                assert_eq!(
                    events[1]["choices"][0]["delta"]["tool_calls"][0]["id"],
                    "call_1"
                );
                assert_eq!(events[2]["choices"][0]["finish_reason"], "tool_calls");
                assert_eq!(events[3]["choices"], json!([]));
                assert_eq!(
                    events[3]["usage"]["prompt_tokens_details"]["cached_tokens"],
                    4000
                );
                assert!(r.ends_with("data: [DONE]\n\n"));
            }
        });
    futures_util::future::join_all(requests).await;
    let total = f.state.snapshot().await.total_usage_7d;
    assert_eq!(
        (
            total.requests,
            total.cached_tokens,
            total.cache_write_tokens
        ),
        (12, 48000, 84000)
    );
    let mut journal = f.state.store.load_usage().unwrap();
    let rows = journal.summaries(Utc::now());
    assert_eq!(
        rows.values().map(|r| r.all_time.cached_tokens).sum::<u64>(),
        48000
    );
}

#[test]
fn replay_assistant_text_as_an_easy_input_message_before_tool_calls() {
    let req = json!({"messages":[
        {"role":"assistant","content":[{"type":"text","text":"I will "},{"type":"text","text":"check."},
            {"type":"tool_use","name":"Read","id":"call_a","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_a","content":"ok"}]}
    ]});
    let body = anthropic::translate(&req, "gpt-6.2-sol", None).unwrap();
    assert_eq!(
        body["input"][0],
        json!({"role":"assistant","content":"I will check."})
    );
    assert_eq!(body["input"][1]["type"], "function_call");
    let chat = chat::translate(&json!({"messages":[
        {"role":"assistant","content":[{"type":"text","text":"I will check."}]}
    ]}));
    assert_eq!(chat["input"][0]["content"], "I will check.");
}

#[tokio::test]
async fn claude_ephemeral_markers_use_implicit_caching_on_sol() {
    let f = fixture(Router::new().route("/responses", post(|Json(body):Json<Value>|async move {
        if body.to_string().contains("prompt_cache_breakpoint") {
            return (axum::http::StatusCode::BAD_REQUEST,json!({"error":{"code":"invalid_parameter",
                "message":"prompt_cache_breakpoint is not supported on this model"}}).to_string());
        }
        assert_eq!(body["model"],"gpt-6.2-sol");
        assert_eq!(body["input"][0]["content"][0]["text"],"rules");
        assert_eq!(body["input"][1]["content"][0]["text"],"continue");
        assert!(body["prompt_cache_key"].is_string());
        (axum::http::StatusCode::OK,frames(&[json!({"type":"response.completed","response":{
            "output":[{"type":"message","content":[{"type":"output_text","text":"OK"}]}],"usage":usage()
        }})]))
    }))).await;
    for stream in [true, false] {
        let response=reqwest::Client::new().post(format!("{}/v1/messages?beta=true",f.url))
            .bearer_auth(&f.key).header("x-claude-code-session-id","sol-test")
            .json(&json!({"model":"gpt-6.2-sol","stream":stream,"max_tokens":64,
                "system":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral","ttl":"1h"}}],
                "messages":[{"role":"user","content":[{"type":"text","text":"continue","cache_control":{"type":"ephemeral"}}]}]
            })).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(response
            .text()
            .await
            .unwrap()
            .contains("\"cache_read_input_tokens\":4000"));
    }
    let usage = f.state.snapshot().await.total_usage_5h;
    assert_eq!(
        (usage.requests, usage.errors, usage.cached_tokens),
        (2, 0, 8000)
    );
}

type Hits = Arc<std::sync::Mutex<Vec<String>>>;

/// An upstream that answers by bearer token, recording who was asked.
fn scripted(
    hits: Hits,
    answer: impl Fn(&str) -> (StatusCode, String) + Clone + Send + Sync + 'static,
) -> Router {
    Router::new().route(
        "/responses",
        post(move |headers: HeaderMap| {
            let (hits, answer) = (hits.clone(), answer.clone());
            async move {
                let token = header(&headers, "authorization")
                    .unwrap_or_default()
                    .trim_start_matches("Bearer ")
                    .to_owned();
                hits.lock().unwrap().push(token.clone());
                answer(&token)
            }
        }),
    )
}

const LIMIT: &str =
    r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"Limit"}}"#;

fn completed() -> String {
    frames(&[json!({"type":"response.completed","response":{
        "output":[{"type":"message","content":[{"type":"output_text","text":"OK"}]}],"usage":usage()
    }})])
}

async fn ask(f: &Fixture, endpoint: &str, stream: bool) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}/v1/{endpoint}", f.url))
        .bearer_auth(&f.key)
        .json(&json!({"model":"gpt-test","stream":stream,"input":"hi",
            "messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_limited_pool_is_left_alone_for_an_hour_then_used_again() {
    let hits = Hits::default();
    let open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let refilled = open.clone();
    let f = fixture(scripted(hits.clone(), move |_| {
        if refilled.load(Ordering::Relaxed) {
            (StatusCode::OK, completed())
        } else {
            (StatusCode::TOO_MANY_REQUESTS, LIMIT.into())
        }
    }))
    .await;
    for round in 0..4 {
        let endpoint = ["responses", "chat/completions", "messages", "responses"][round];
        let r = ask(&f, endpoint, round == 3).await;
        assert_eq!(r.status(), 429, "{endpoint}");
        let wait: u64 = r.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((3500..=3600).contains(&wait), "{wait}");
    }
    // Each account was asked once; nothing was sent after that.
    assert_eq!(hits.lock().unwrap().len(), 2);
    let pool = f.state.snapshot().await.pool;
    assert_eq!(pool.status, "limited");
    f.state.maintain().await;
    assert_eq!(hits.lock().unwrap().len(), 2);

    open.store(true, Ordering::Relaxed);
    assert_eq!(ask(&f, "responses", false).await.status(), 429);
    end_pause(&f, "a").await;
    end_pause(&f, "b").await;
    let snapshot = f.state.snapshot().await;
    assert_eq!(snapshot.pool.status, "ready");
    assert!(snapshot
        .accounts
        .iter()
        .all(|a| a.availability == "ready" && a.last_error.is_none()));
    assert_eq!(ask(&f, "responses", false).await.status(), 200);
}

#[tokio::test]
async fn a_limit_inside_a_successful_stream_moves_to_the_next_account() {
    for (endpoint, stream) in [
        ("responses", true),
        ("responses", false),
        ("chat/completions", true),
        ("messages", false),
    ] {
        let hits = Hits::default();
        let f = fixture(scripted(hits.clone(), |token| {
            let body = if token == "fixture-a" {
                frames(&[
                    json!({"type":"response.created","response":{}}),
                    json!({"type":"response.failed","response":{"error":{
                        "code":"subscription_sharing_usage_limit_exceeded","message":"Limit"}}}),
                ])
            } else {
                completed()
            };
            (StatusCode::OK, body)
        }))
        .await;
        f.state.config.write().await.routing_strategy = RoutingStrategy::Pinned;
        f.state.config.write().await.active_account_id = Some("a".into());
        let r = ask(&f, endpoint, stream).await;
        assert_eq!(r.status(), 200, "{endpoint} {stream}");
        let text = r.text().await.unwrap();
        assert!(text.contains("OK") && !text.contains("Limit"), "{text}");
        assert_eq!(*hits.lock().unwrap(), ["fixture-a", "fixture-b"]);
        assert_eq!(
            f.state.select_candidate_accounts(None, None).await,
            ["b"],
            "{endpoint} {stream}"
        );
    }
}

/// A token endpoint that issues `fresh`, counting the calls.
fn token_route(calls: Hits, delay_ms: u64) -> Router {
    Router::new().route(
        "/token",
        post(move || {
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push("refresh".into());
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                json!({"access_token":"fresh","refresh_token":"rotated","expires_in":"3600"})
                    .to_string()
            }
        }),
    )
}

#[tokio::test]
async fn a_refused_session_is_refreshed_and_retried_not_disconnected() {
    let hits = Hits::default();
    let refreshes = Hits::default();
    let f = fixture(
        scripted(hits.clone(), |token| {
            if token == "fresh" {
                (StatusCode::OK, completed())
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    r#"{"detail":"Provided authentication token is expired."}"#.into(),
                )
            }
        })
        .merge(token_route(refreshes.clone(), 50)),
    )
    .await;
    f.state.config.write().await.routing_strategy = RoutingStrategy::Pinned;
    f.state.config.write().await.active_account_id = Some("a".into());
    let (one, two) = tokio::join!(ask(&f, "responses", false), ask(&f, "responses", false));
    assert_eq!(
        (one.status(), two.status()),
        (StatusCode::OK, StatusCode::OK)
    );
    assert_eq!(refreshes.lock().unwrap().len(), 1);
    let saved = f.state.store.load_accounts().unwrap();
    assert_eq!(saved[0].refresh_token.as_deref(), Some("rotated"));
    assert_eq!(saved[0].health, AccountHealth::Ready);
}

async fn expire(f: &Fixture, id: &str) {
    let mut accounts = f.state.accounts.write().await;
    accounts.iter_mut().find(|a| a.id == id).unwrap().expires_at =
        Utc::now() - chrono::Duration::seconds(5);
}

#[tokio::test]
async fn a_hung_up_client_cannot_lose_a_rotated_refresh_token() {
    let f = fixture(token_route(Hits::default(), 200)).await;
    expire(&f, "a").await;
    let abandoned = tokio::time::timeout(
        std::time::Duration::from_millis(40),
        f.state.ensure_fresh_access_token("a"),
    )
    .await;
    assert!(abandoned.is_err());
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let saved = f.state.store.load_accounts().unwrap();
    assert_eq!(saved[0].refresh_token.as_deref(), Some("rotated"));
}

#[tokio::test]
async fn a_refresh_does_not_overwrite_a_newer_sign_in() {
    let f = fixture(token_route(Hits::default(), 200)).await;
    expire(&f, "a").await;
    let state = f.state.clone();
    let refresh = tokio::spawn(async move { state.ensure_fresh_access_token("a").await });
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let mut newer = f.state.accounts.read().await[0].clone();
    newer.access_token = "reconnected".into();
    newer.refresh_token = Some("reconnected-refresh".into());
    f.state.upsert_account(newer).await.unwrap();
    assert_eq!(refresh.await.unwrap().unwrap(), "reconnected");
    assert_eq!(
        f.state.accounts.read().await[0].refresh_token.as_deref(),
        Some("reconnected-refresh")
    );
}

#[tokio::test]
async fn only_a_dead_refresh_token_disconnects_an_account() {
    let body = Arc::new(std::sync::Mutex::new((
        StatusCode::INTERNAL_SERVER_ERROR,
        "<html>oops</html>".to_string(),
    )));
    let served = body.clone();
    let f = fixture(Router::new().route(
        "/token",
        post(move || {
            let reply = served.lock().unwrap().clone();
            async move { reply }
        }),
    ))
    .await;
    expire(&f, "a").await;
    assert_eq!(
        f.state.ensure_fresh_access_token("a").await,
        Err(TokenError::Temporary)
    );
    assert_eq!(
        f.state.accounts.read().await[0].health,
        AccountHealth::RefreshError
    );
    assert!(f.state.accounts.read().await[0].refresh_token.is_some());
    // Once the back-off ends, the next attempt learns the session is dead.
    end_pause(&f, "a").await;
    *body.lock().unwrap() = (
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"refresh_token_expired","message":"Expired"}}"#.into(),
    );
    assert_eq!(
        f.state.ensure_fresh_access_token("a").await,
        Err(TokenError::SignIn)
    );
    assert_eq!(
        f.state.accounts.read().await[0].health,
        AccountHealth::Revoked
    );
}

#[tokio::test]
async fn an_unusable_pool_says_whether_to_sign_in_or_wait() {
    let f = fixture(Router::new()).await;
    for a in f.state.accounts.write().await.iter_mut() {
        a.require_sign_in(Utc::now(), "invalid_grant".into());
    }
    let response = ask(&f, "responses", false).await;
    assert_eq!(response.status(), 503);
    assert!(response.headers().get("retry-after").is_none());
    assert!(response.text().await.unwrap().contains("choose Reconnect"));
    f.state.accounts.write().await[0].health = AccountHealth::Ready;
    f.state.accounts.write().await[0].on_auth_trouble(Utc::now(), "offline".into());
    let response = ask(&f, "responses", false).await;
    assert_eq!(response.status(), 503);
    assert!(response.headers().get("retry-after").is_some());
    assert!(response.text().await.unwrap().contains("tries again in"));
}

#[tokio::test]
async fn nothing_cuts_a_pause_short_or_slips_past_it() {
    let f = fixture(Router::new()).await;
    let early = Utc::now();
    f.state
        .refused("a", Refusal::RateLimited, early, "limit")
        .await;
    let until = f.state.accounts.read().await[0].limited_until;
    for refusal in [Refusal::Auth, Refusal::NotEligible] {
        f.state.refused("a", refusal, Utc::now(), "other").await;
    }
    f.state.succeeded("a", Utc::now()).await;
    let mut reconnected = f.state.accounts.read().await[0].clone();
    reconnected.health = AccountHealth::Ready;
    reconnected.limited_until = None;
    f.state.upsert_account(reconnected).await.unwrap();
    let account = f.state.accounts.read().await[0].clone();
    assert_eq!(account.health, AccountHealth::RateLimited);
    assert_eq!(account.limited_until, until);
    assert_eq!(f.state.can_send("a").await, Err(true));
    assert_eq!(f.state.can_send("b").await, Ok(()));
}

#[tokio::test]
async fn an_unknown_stream_failure_is_not_resent() {
    let hits = Hits::default();
    let f = fixture(scripted(hits.clone(), |_| {
        let body = frames(&[json!({"type":"response.failed","response":{"error":{
            "code":"content_policy_violation","message":"No"}}})]);
        (StatusCode::OK, body)
    }))
    .await;
    assert_eq!(ask(&f, "responses", false).await.status(), 502);
    assert_eq!(hits.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn web_pages_cannot_reach_the_proxy() {
    let f = fixture(Router::new()).await;
    let client = reqwest::Client::new();
    let get = |header: &'static str, value: &'static str| {
        client
            .get(format!("{}/v1/models", f.url))
            .bearer_auth(&f.key)
            .header(header, value)
            .send()
    };
    assert_eq!(
        get("origin", "https://evil.example")
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        get("host", "rebound.example:8787").await.unwrap().status(),
        403
    );
    assert_eq!(
        get("origin", "http://localhost:3000")
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(get("host", "localhost:8787").await.unwrap().status(), 200);
    assert_eq!(
        get("origin", "app://obsidian.md").await.unwrap().status(),
        200
    );
    let missing = client
        .get(format!("{}/v1/nothing", f.url))
        .bearer_auth(&f.key)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert!(missing.json::<Value>().await.unwrap()["error"]["message"].is_string());
}

fn usage() -> Value {
    json!({
        "input_tokens": 12000, "output_tokens": 32,
        "input_tokens_details": {
            "cached_tokens": 4000, "cache_write_tokens": 7000,
            "cache_write_tokens_details": {"ttl_30m_tokens": 6000, "ttl_12h_tokens": 1000}
        },
        "output_tokens_details": {"reasoning_tokens": 12}
    })
}

#[test]
fn chat_reports_cache_subsets_without_adding_them_to_totals() {
    let chat = extract_chat_usage(Some(&usage()));
    assert_eq!(chat["prompt_tokens"], 12000);
    assert_eq!(chat["total_tokens"], 12032);
    assert_eq!(chat["prompt_tokens_details"]["cached_tokens"], 4000);
    assert_eq!(chat["prompt_tokens_details"]["cache_write_tokens"], 7000);
    assert_eq!(
        chat["prompt_tokens_details"]["cache_write_tokens_details"]["ttl_12h_tokens"],
        1000
    );
    assert_eq!(chat["completion_tokens_details"]["reasoning_tokens"], 12);
}

#[test]
fn missing_usage_is_not_an_observed_zero() {
    assert!(extract_chat_usage(None).is_null());
    let unknown = extract_chat_usage(Some(&json!({"input_tokens": 2000})));
    assert!(unknown
        .pointer("/prompt_tokens_details/cached_tokens")
        .is_none());
    let miss = extract_chat_usage(Some(&json!({
        "input_tokens": 2000, "input_tokens_details":{"cached_tokens":0}
    })));
    assert_eq!(miss["prompt_tokens_details"]["cached_tokens"], 0);
}

#[test]
fn chat_system_prefix_stays_in_history_with_breakpoints() {
    let req = chat::translate(&json!({"model":"gpt-6.2-sol", "prompt_cache_key":"work",
        "prompt_cache_options":{"mode":"implicit"}, "messages":[
        {"role":"system","content":[{"type":"text","text":"prefix","prompt_cache_breakpoint":{"mode":"explicit"}}]},
        {"role":"user","content":"question"}
    ]}));
    assert_eq!(req["prompt_cache_key"], "work");
    assert_eq!(req["prompt_cache_options"]["mode"], "implicit");
    let items = &req["input"];
    assert_eq!(items[0]["role"], "developer");
    assert_eq!(items[0]["content"][0]["type"], "input_text");
    assert_eq!(
        items[0]["content"][0]["prompt_cache_breakpoint"]["mode"],
        "explicit"
    );
    assert_eq!(items[1]["content"], "question");
}

#[test]
fn anthropic_prefix_tool_history_and_private_metadata() {
    let body = json!({
        "system":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral"}}],
        "tools":[{"name":"Read","input_schema":{"type":"object"}}],
        "messages":[
            {"role":"user","content":"hello"},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_a","name":"Read","input":{"file":"a"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_a","content":[{"type":"text","text":"ok"}]},{"type":"text","text":"next"}]}
        ],
        "metadata":{"user_id":"private"}, "tool_choice":{"type":"tool","name":"Read"}
    });
    let translated = anthropic::translate(&body, "gpt-6.2-sol", Some("session")).unwrap();
    assert_eq!(translated["input"][0]["role"], "developer");
    assert_eq!(translated["input"][0]["content"][0]["text"], "rules");
    assert!(!translated.to_string().contains("prompt_cache_breakpoint"));
    assert_eq!(translated["input"][2]["arguments"], "{\"file\":\"a\"}");
    assert_eq!(translated["input"][3]["call_id"], "call_a");
    assert_eq!(translated["input"][3]["type"], "function_call_output");
    assert_eq!(translated["input"][4]["content"][0]["text"], "next");
    assert_eq!(translated["tools"][0]["parameters"]["type"], "object");
    assert_eq!(
        translated["tool_choice"],
        json!({"type":"function","name":"Read"})
    );
    assert!(translated["prompt_cache_key"].is_string());
    assert!(!translated.to_string().contains("private"));
    assert!(!translated.to_string().contains("session"));
    assert!(!translated.to_string().contains("cache_control"));
}

#[tokio::test]
#[ignore = "requires the Claude Code CLI on PATH; only local fixture servers are used"]
async fn installed_claude_code() {
    cli_round_trip(true).await;
    cli_round_trip(false).await;
}

async fn cli_round_trip(bare: bool) {
    let inputs = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = inputs.clone();
    let f = fixture(Router::new().route(
        "/responses",
        post(move |Json(body): Json<Value>| async move {
            let has_result = body["input"].as_array().unwrap().iter().any(|v| {
                v["type"] == "function_call_output"
                    && v["call_id"] == "call_1"
                    && v["output"].to_string().contains("fixture-content")
            });
            captured.lock().await.push(body);
            if has_result {
                frames(&[
                    json!({"type":"response.output_text.delta","delta":"fixture-ok"}),
                    json!({"type":"response.completed","response":{"usage":usage(),"output":[
                        {"type":"message","content":[{"type":"output_text","text":"fixture-ok"}]}
                    ]}}),
                ])
            } else {
                tool_events("sample.txt")
            }
        }),
    ))
    .await;
    std::fs::write(f.dir.join("sample.txt"), "fixture-content").unwrap();
    let mut cmd = tokio::process::Command::new("claude");
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_uppercase();
        if name.starts_with("CLAUDE") || name.starts_with("ANTHROPIC") {
            cmd.env_remove(key);
        }
    }
    let config = f.dir.join("claude");
    std::fs::create_dir_all(&config).unwrap();
    if bare {
        cmd.arg("--bare")
            .env("ANTHROPIC_API_KEY", &f.key)
            .env("ANTHROPIC_BASE_URL", &f.url)
            .env("ANTHROPIC_MODEL", "gpt-test");
    } else {
        let settings = json!({"env":{"ANTHROPIC_AUTH_TOKEN":f.key,"ANTHROPIC_BASE_URL":f.url,
            "ANTHROPIC_MODEL":"gpt-test","CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY":"1","ENABLE_TOOL_SEARCH":"false"}});
        std::fs::write(config.join("settings.json"), settings.to_string()).unwrap();
        cmd.args(["--setting-sources", "user"]);
    }
    cmd.current_dir(&f.dir)
        .env("CLAUDE_CONFIG_DIR", config)
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .args([
            "--no-session-persistence",
            "--strict-mcp-config",
            "--tools",
            "Read",
            "--allowedTools",
            "Read",
            "--output-format",
            "json",
            "--max-turns",
            "3",
            "-p",
            "Read sample.txt",
        ])
        .kill_on_drop(true);
    let result = tokio::time::timeout(std::time::Duration::from_secs(40), cmd.output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success(),
        "{stdout} {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let value: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["result"], "fixture-ok");
    let inputs = inputs.lock().await;
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0]["model"], "gpt-test");
    assert!(inputs[0]["prompt_cache_key"].is_string());
    assert_eq!(inputs[0]["prompt_cache_key"], inputs[1]["prompt_cache_key"]);
    assert_eq!(inputs[0]["tools"][0]["type"], "namespace");
    assert_eq!(inputs[0]["tools"][0]["tools"][0]["name"], "Read");
    assert!(inputs[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["type"] == "function_call"
            && item["namespace"] == "client"
            && item["call_id"] == "call_1"));
    assert_eq!(
        value["usage"]["cache_read_input_tokens"], 8000,
        "{}",
        value["usage"]
    );
    assert_eq!(value["usage"]["cache_creation_input_tokens"], 14000);
    assert_eq!(value["usage"]["input_tokens"], 2000);
    assert_eq!(f.state.snapshot().await.total_usage_5h.total_tokens, 24064);
}

#[test]
fn anthropic_usage_subtracts_reads_and_writes_once() {
    let u = Tokens::parse(Some(&usage())).anthropic();
    assert_eq!(u["input_tokens"], 1000);
    assert_eq!(u["cache_creation_input_tokens"], 7000);
    assert_eq!(u["cache_read_input_tokens"], 4000);
    assert_eq!(u["output_tokens"], 32);
    let invalid = Tokens::parse(Some(&json!({
        "input_tokens":100,"input_tokens_details":{"cached_tokens":200}
    })))
    .anthropic();
    assert_eq!(invalid["input_tokens"], 100);
    assert!(invalid.get("cache_read_input_tokens").is_none());
}

#[test]
fn fragmented_events_preserve_utf8_and_usage() {
    let raw = ":ping\r\n\r\nevent: response.completed\r\ndata: {\"response\":{\"text\":\"☀\",\r\ndata: \"usage\":{\"input_tokens_details\":{\"cached_tokens\":8192}}}}\r\n\r\ndata: [DONE]\n\n";
    for size in 1..raw.len() {
        let mut decoder = SseDecoder::default();
        let events: Vec<_> = raw
            .as_bytes()
            .chunks(size)
            .flat_map(|c| decoder.push(c))
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "response.completed");
        assert_eq!(events[0]["response"]["text"], "☀");
        assert_eq!(
            events[0]["response"]["usage"]["input_tokens_details"]["cached_tokens"],
            8192
        );
    }
}
