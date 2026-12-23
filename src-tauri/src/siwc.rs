use crate::models::{
    AccountHealth, AccountProfile, ModelInfo, SIWC_AUTHORIZE_URL, SIWC_DYNAMIC_CLIENT_ID,
    SIWC_FULL_SCOPES, SIWC_ISSUER, SIWC_JWKS_URL, SIWC_PLAN_SCOPE, SIWC_RESOURCE, SIWC_TOKEN_URL,
};
use axum::extract::{Query, State};
use axum::response::Html;
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use rand::RngCore;
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex};
use url::Url;
use uuid::Uuid;

/// Short, so a stalled token endpoint cannot hold an account's refresh lock.
const TOKEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, thiserror::Error)]
pub enum SiwcError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("OAuth callback error: {0}")]
    OAuth(String),
    #[error("ID token verification failed: {0}")]
    IdToken(String),
    #[error("Token refresh failed ({code}): {message}")]
    RefreshFailed { code: String, message: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Sign-in timed out before browser callback arrived")]
    Timeout,
}

#[derive(Debug, Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    client_id: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    token_type: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
    earliest_refresh_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    sub: String,
    email: Option<String>,
    name: Option<String>,
    picture: Option<String>,
    nonce: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelsApiResponse {
    #[serde(default)]
    models: Vec<RawModelEntry>,
}

#[derive(Debug, Deserialize)]
struct RawModelEntry {
    slug: String,
    display_name: Option<String>,
    visibility: Option<String>,
}

pub struct AuthFlowRequest {
    pub oauth_name: String,
    pub host_id: String,
    pub existing: Option<AccountProfile>,
    pub force_consent: bool,
}

pub struct PendingAuthFlow {
    pub authorize_url: String,
    pub redirect_uri: String,
    pub state: String,
    pub nonce: String,
    pub code_verifier: String,
    pub expected_client_id: Option<String>,
    pub existing_profile: Option<AccountProfile>,
    listener: TcpListener,
}

struct Attempt {
    id: String,
    stop: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
pub struct SignIns(Mutex<Option<Attempt>>);

impl SignIns {
    pub async fn cancel(&self, id: &str) -> bool {
        let mut active = self.0.lock().await;
        let Some(attempt) = active.as_mut().filter(|a| a.id == id) else {
            return false;
        };
        if let Some(stop) = attempt.stop.take() {
            let _ = stop.send(());
        }
        true
    }

    // Only the winner of the final lock may commit a profile. An accepted
    // cancellation wins even if the HTTP request completed in the same poll.
    pub async fn run<T>(
        &self,
        id: String,
        login: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<Option<T>, String> {
        let (stop, cancelled) = oneshot::channel();
        {
            let mut active = self.0.lock().await;
            if active.is_some() {
                return Err("A sign-in is already in progress.".into());
            }
            *active = Some(Attempt {
                id,
                stop: Some(stop),
            });
        }
        let result = tokio::select! {
            biased;
            _ = cancelled => Ok(None),
            result = login => result.map(Some),
        };
        let active = self.0.lock().await.take();
        if active.and_then(|a| a.stop).is_some() {
            result
        } else {
            Ok(None)
        }
    }
}

fn random_b64url(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn pkce_challenge_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Binds an ephemeral RFC 8252 loopback callback listener strictly on 127.0.0.1:/auth/callback
/// and builds the SIWC-OSS authorization URL.
pub async fn start_auth_flow(req: AuthFlowRequest) -> Result<PendingAuthFlow, SiwcError> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{}/auth/callback", port);

    let state = random_b64url(24);
    let nonce = random_b64url(24);
    let code_verifier = random_b64url(48);
    let code_challenge = pkce_challenge_s256(&code_verifier);

    let mut url = Url::parse(SIWC_AUTHORIZE_URL).expect("static authorize URL is valid");
    {
        let mut q = url.query_pairs_mut();
        if let Some(existing) = &req.existing {
            q.append_pair("client_id", &existing.client_id);
            if !existing.id_token.is_empty() {
                q.append_pair("id_token_hint", &existing.id_token);
            }
            if !existing.email.is_empty() {
                q.append_pair("login_hint", &existing.email);
            }
            if req.force_consent {
                q.append_pair("prompt", "consent");
            }
        } else {
            q.append_pair("client_id", SIWC_DYNAMIC_CLIENT_ID);
            q.append_pair("agent_name_hint", &req.oauth_name);
        }
        q.append_pair("ext_agent_host_id", &req.host_id);
        q.append_pair("response_type", "code");
        q.append_pair("redirect_uri", &redirect_uri);
        q.append_pair("scope", SIWC_FULL_SCOPES);
        q.append_pair("resource", SIWC_RESOURCE);
        q.append_pair("state", &state);
        q.append_pair("nonce", &nonce);
        q.append_pair("code_challenge", &code_challenge);
        q.append_pair("code_challenge_method", "S256");
    }

    Ok(PendingAuthFlow {
        authorize_url: url.to_string(),
        redirect_uri,
        state,
        nonce,
        code_verifier,
        expected_client_id: req.existing.as_ref().map(|a| a.client_id.clone()),
        existing_profile: req.existing,
        listener,
    })
}

type Callback = Arc<(String, Mutex<Option<oneshot::Sender<CallbackQuery>>>)>;

async fn handle_callback(
    State(pending): State<Callback>,
    Query(query): Query<CallbackQuery>,
) -> Html<String> {
    // Only the reply carrying this attempt's state may finish it; anything else
    // on the port is ignored so it cannot abort the sign-in.
    let ours = query.state.as_deref() == Some(pending.0.as_str());
    let ok = ours && query.error.is_none() && query.code.is_some();
    let tx = if ours {
        pending.1.lock().await.take()
    } else {
        None
    };
    if let Some(tx) = tx {
        let _ = tx.send(query);
    }
    if ok {
        Html(
            r#"<!doctype html><html><body style="font-family:system-ui,-apple-system,sans-serif;background:#0b0f14;color:#e6edf3;display:grid;place-items:center;height:100vh;margin:0">
            <div style="text-align:center;max-width:420px;padding:32px;border:1px solid #1f2937;border-radius:14px;background:#111827">
              <h2 style="margin:0 0 8px">Return to SIWC Hub</h2>
              <p style="color:#9ca3af;margin:0">You can close this tab. Check the app for your sign-in status.</p>
            </div></body></html>"#
                .to_string(),
        )
    } else {
        Html(
            r#"<!doctype html><html><body style="font-family:system-ui,-apple-system,sans-serif;background:#0b0f14;color:#e6edf3;display:grid;place-items:center;height:100vh;margin:0">
            <div style="text-align:center;max-width:420px;padding:32px;border:1px solid #7f1d1d;border-radius:14px;background:#111827">
              <h2 style="margin:0 0 8px;color:#f87171">Sign-in not completed</h2>
              <p style="color:#9ca3af;margin:0">Return to SIWC Hub for details.</p>
            </div></body></html>"#
                .to_string(),
        )
    }
}

/// Waits for the loopback callback, validates state & client_id, exchanges the code,
/// verifies the RS256 ID token against OpenAI JWKS, and returns the AccountProfile.
pub async fn complete_auth_flow(
    http: &Client,
    pending: PendingAuthFlow,
) -> Result<AccountProfile, SiwcError> {
    let (tx, rx) = oneshot::channel::<CallbackQuery>();
    let app = Router::new()
        .route("/auth/callback", get(handle_callback))
        .with_state(Arc::new((pending.state.clone(), Mutex::new(Some(tx)))));
    // Keep the socket in this future. Dropping it on cancel, failure, or
    // timeout immediately stops accepting browser callbacks.
    let cb = tokio::select! {
        result = async { axum::serve(pending.listener, app).await } => {
            result?;
            return Err(SiwcError::OAuth("Callback server stopped".into()));
        }
        _ = tokio::time::sleep(std::time::Duration::from_secs(300)) => return Err(SiwcError::Timeout),
        result = rx => result.map_err(|_| SiwcError::OAuth("Callback channel closed".into()))?,
    };

    if cb.state.as_deref() != Some(pending.state.as_str()) {
        return Err(SiwcError::OAuth("OAuth state mismatch".to_string()));
    }
    if let Some(err) = cb.error {
        let desc = cb.error_description.unwrap_or_default();
        return Err(SiwcError::OAuth(format!("{}: {}", err, desc)));
    }
    let code = cb
        .code
        .ok_or_else(|| SiwcError::OAuth("Missing authorization code".to_string()))?;

    // Determine issued client_id per SIWC-OSS contract:
    // - New registration MUST return an issued client_id (never dynamic_agent_client).
    // - Reauthorization reuses the saved client_id and rejects a mismatched client_id.
    let issued_client_id = match (&pending.expected_client_id, cb.client_id) {
        (None, Some(cid)) if !cid.is_empty() && cid != SIWC_DYNAMIC_CLIENT_ID => cid,
        (None, _) => {
            return Err(SiwcError::OAuth(
                "New registration callback did not return a valid issued client_id".to_string(),
            ))
        }
        (Some(expected), Some(returned)) if &returned != expected => {
            return Err(SiwcError::OAuth(
                "Callback client_id did not match saved account registration".to_string(),
            ))
        }
        (Some(expected), _) => expected.clone(),
    };

    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", issued_client_id.as_str()),
        ("code", code.as_str()),
        ("code_verifier", pending.code_verifier.as_str()),
        ("redirect_uri", pending.redirect_uri.as_str()),
        ("resource", SIWC_RESOURCE),
    ];

    let resp = http
        .post(SIWC_TOKEN_URL)
        .timeout(TOKEN_TIMEOUT)
        .form(&form)
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(SiwcError::OAuth(format!(
            "Token exchange failed (HTTP {}): {}",
            status, body
        )));
    }
    let tok: TokenResponse = resp.json().await?;
    let id_token = tok.id_token.ok_or_else(|| {
        SiwcError::IdToken("Token response missing required id_token".to_string())
    })?;

    let claims = verify_id_token(http, &id_token, &issued_client_id, &pending.nonce).await?;

    // For returning accounts, confirm verified subject matches before replacing credentials.
    if let Some(existing) = &pending.existing_profile {
        if existing.subject != claims.sub {
            return Err(SiwcError::IdToken(
                "Verified ID token subject does not match the selected account".to_string(),
            ));
        }
    }

    let scopes: Vec<String> = tok
        .scope
        .unwrap_or_default()
        .split_whitespace()
        .map(String::from)
        .collect();
    let plan_usage_enabled = scopes.iter().any(|s| s == SIWC_PLAN_SCOPE);

    let now = Utc::now();
    let expires_in = tok.expires_in.unwrap_or(3600);
    let expires_at = now + Duration::seconds(expires_in);
    let earliest_refresh_at = tok
        .earliest_refresh_at
        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0));

    // A rate-limited account is sent nothing, a model listing included.
    let paused = pending
        .existing_profile
        .as_ref()
        .is_some_and(|a| a.paused(Utc::now()));
    let models = if plan_usage_enabled && !paused {
        fetch_models(http, &format!("{SIWC_RESOURCE}/models"), &tok.access_token)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let models_fetched_at = (!models.is_empty()).then_some(now);

    let health = if plan_usage_enabled {
        AccountHealth::Ready
    } else {
        AccountHealth::NoPlanScope
    };

    Ok(AccountProfile {
        id: pending
            .existing_profile
            .as_ref()
            .map(|a| a.id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        client_id: issued_client_id,
        issuer: SIWC_ISSUER.to_string(),
        subject: claims.sub,
        email: claims
            .email
            .unwrap_or_else(|| "unknown@chatgpt".to_string()),
        name: claims.name,
        picture: claims.picture,
        id_token,
        access_token: tok.access_token,
        refresh_token: tok.refresh_token.or_else(|| {
            pending
                .existing_profile
                .as_ref()
                .and_then(|a| a.refresh_token.clone())
        }),
        token_type: tok.token_type.unwrap_or_else(|| "Bearer".to_string()),
        expires_at,
        earliest_refresh_at,
        scopes,
        plan_usage_enabled,
        health,
        last_error: None,
        cooldown_until: None,
        models,
        created_at: pending
            .existing_profile
            .as_ref()
            .map(|a| a.created_at)
            .unwrap_or(now),
        updated_at: now,
        failures: 0,
        blocked_at: None,
        limited_until: None,
        refreshed_at: Some(now),
        models_fetched_at,
    })
}

async fn verify_id_token(
    http: &Client,
    id_token: &str,
    expected_client_id: &str,
    expected_nonce: &str,
) -> Result<IdTokenClaims, SiwcError> {
    let header = decode_header(id_token).map_err(|e| SiwcError::IdToken(e.to_string()))?;
    let kid = header
        .kid
        .ok_or_else(|| SiwcError::IdToken("ID token missing kid header".to_string()))?;

    let jwks: JwkSet = http
        .get(SIWC_JWKS_URL)
        .timeout(TOKEN_TIMEOUT)
        .send()
        .await?
        .json()
        .await?;
    let jwk = jwks
        .find(&kid)
        .ok_or_else(|| SiwcError::IdToken(format!("No matching JWKS key for kid={}", kid)))?;

    let decoding_key = DecodingKey::from_jwk(jwk).map_err(|e| SiwcError::IdToken(e.to_string()))?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[SIWC_ISSUER]);
    validation.set_audience(&[expected_client_id]);

    let token_data = decode::<IdTokenClaims>(id_token, &decoding_key, &validation)
        .map_err(|e| SiwcError::IdToken(e.to_string()))?;

    if token_data.claims.nonce.as_deref() != Some(expected_nonce) {
        return Err(SiwcError::IdToken("ID token nonce mismatch".to_string()));
    }

    Ok(token_data.claims)
}

/// Freshly issued credentials. Applying only these leaves an account's health,
/// models and labels to whoever else changed them meanwhile.
pub struct Refreshed {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub expires_at: DateTime<Utc>,
    pub earliest_refresh_at: Option<DateTime<Utc>>,
}

/// A number that some servers send as a string.
fn lenient_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f as i64))
        .or_else(|| value.as_str()?.parse().ok())
}

/// The error code and description from a flat OAuth or nested API error body.
fn oauth_error(body: &str) -> (String, String) {
    let value: Value = serde_json::from_str(body).unwrap_or_default();
    let code = value["error"]
        .as_str()
        .or_else(|| value["error"]["code"].as_str())
        .or_else(|| value["code"].as_str())
        .unwrap_or("refresh_error");
    let message = value["error_description"]
        .as_str()
        .or_else(|| value["error"]["message"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| body.chars().take(300).collect());
    (code.to_owned(), message)
}

/// Exchanges the rotating refresh token. The caller must apply the result even
/// if its own request goes away: the old token is spent once this succeeds.
pub async fn refresh_account_tokens(
    http: &Client,
    token_url: &str,
    account: &AccountProfile,
) -> Result<Refreshed, SiwcError> {
    let failed = |code: &str, message: &str| SiwcError::RefreshFailed {
        code: code.to_owned(),
        message: message.to_owned(),
    };
    let refresh_token = account.refresh_token.as_deref().ok_or_else(|| {
        failed(
            "missing_refresh_token",
            "No refresh token saved; sign in again",
        )
    })?;

    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", account.client_id.as_str()),
        ("refresh_token", refresh_token),
        ("resource", SIWC_RESOURCE),
    ];

    let resp = http
        .post(token_url)
        .timeout(TOKEN_TIMEOUT)
        .form(&form)
        .send()
        .await?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        let (code, message) = oauth_error(&body);
        return Err(SiwcError::RefreshFailed { code, message });
    }

    let value: Value = serde_json::from_str(&body)
        .map_err(|_| failed("invalid_response", "Unreadable token response"))?;
    let text = |name: &str| value[name].as_str().map(str::to_owned);
    let now = Utc::now();
    Ok(Refreshed {
        access_token: text("access_token")
            .ok_or_else(|| failed("invalid_response", "Token response had no access token"))?,
        refresh_token: text("refresh_token"),
        id_token: text("id_token"),
        scopes: value["scope"]
            .as_str()
            .map(|s| s.split_whitespace().map(String::from).collect()),
        expires_at: now
            + Duration::seconds(
                lenient_i64(&value["expires_in"])
                    .unwrap_or(3600)
                    .clamp(0, 31_536_000),
            ),
        earliest_refresh_at: lenient_i64(&value["earliest_refresh_at"])
            .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0)),
    })
}

/// Revokes the account's refresh token at OpenAI. Returns false when that could
/// not be confirmed.
pub async fn revoke_account(http: &Client, revoke_url: &str, account: &AccountProfile) -> bool {
    let Some(rt) = &account.refresh_token else {
        return true;
    };
    let form = [
        ("token", rt.as_str()),
        ("token_type_hint", "refresh_token"),
        ("client_id", account.client_id.as_str()),
    ];
    // Local removal is complete. Bound the best-effort request instead
    // of inheriting the much longer inference timeout.
    http.post(revoke_url)
        .timeout(std::time::Duration::from_secs(3))
        .form(&form)
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// Fetches visible models (`visibility == "list"`) for a signed-in SIWC account.
pub async fn fetch_models(
    http: &Client,
    models_url: &str,
    access_token: &str,
) -> Result<Vec<ModelInfo>, SiwcError> {
    let resp = http
        .get(models_url)
        .timeout(TOKEN_TIMEOUT)
        .bearer_auth(access_token)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(SiwcError::OAuth(format!(
            "Failed to list models: HTTP {}",
            resp.status()
        )));
    }
    let parsed: ModelsApiResponse = resp.json().await?;
    Ok(parsed
        .models
        .into_iter()
        .filter(|m| m.visibility.as_deref() == Some("list"))
        .map(|m| ModelInfo {
            display_name: m.display_name.unwrap_or_else(|| m.slug.clone()),
            slug: m.slug,
        })
        .collect())
}

/// Checks if a refresh error code is terminal (requires interactive re-sign-in).
pub fn is_terminal_refresh_error(code: &str) -> bool {
    matches!(
        code,
        "invalid_grant"
            | "invalid_refresh_token"
            | "token_expired"
            | "refresh_token_expired"
            | "refresh_token_invalidated"
            | "refresh_token_reused"
            | "missing_refresh_token"
    )
}

/// Per-account single-flight mutex map so concurrent proxy calls never race on rotating refresh tokens.
#[derive(Default)]
pub struct RefreshLocks {
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl RefreshLocks {
    pub async fn lock_for(&self, account_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().await;
        map.entry(account_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unresponsive_revocation_does_not_lock_sign_out() {
        // A proxy that accepts TCP but never completes the tunnel simulates
        // a stalled network without making a request to the real provider.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let http = Client::builder()
            .proxy(reqwest::Proxy::all(proxy).unwrap())
            .build()
            .unwrap();
        let account: AccountProfile = serde_json::from_value(serde_json::json!({
            "id":"test", "client_id":"test", "issuer":"test", "subject":"test", "email":"test",
            "id_token":"", "access_token":"", "refresh_token":"dummy", "token_type":"Bearer",
            "expires_at":Utc::now(), "scopes":[], "plan_usage_enabled":false, "health":"ready",
            "models":[], "created_at":Utc::now(), "updated_at":Utc::now()
        }))
        .unwrap();
        let limit = std::time::Duration::from_secs(4);
        let (attempted, finished) = tokio::join!(
            tokio::time::timeout(limit, listener.accept()),
            tokio::time::timeout(
                limit,
                revoke_account(&http, crate::models::SIWC_REVOKE_URL, &account)
            )
        );
        assert!(attempted.unwrap().is_ok());
        assert!(finished.is_ok(), "sign-out waited on stalled provider");
    }

    #[tokio::test]
    async fn abandoning_login_releases_callback_port() {
        let pending = start_auth_flow(AuthFlowRequest {
            oauth_name: "Hub".into(),
            host_id: "test".into(),
            existing: None,
            force_consent: false,
        })
        .await
        .unwrap();
        let uri = Url::parse(&pending.redirect_uri).unwrap();
        let address = ([127, 0, 0, 1], uri.port().unwrap());
        drop(pending);
        tokio::task::yield_now().await;
        assert!(TcpListener::bind(SocketAddr::from(address)).await.is_ok());
    }

    #[tokio::test]
    async fn callback_reports_provider_denial_without_contacting_token_endpoint() {
        let pending = start_auth_flow(AuthFlowRequest {
            oauth_name: "Hub".into(),
            host_id: "test".into(),
            existing: None,
            force_consent: false,
        })
        .await
        .unwrap();
        let url = format!(
            "{}?state={}&error=access_denied",
            pending.redirect_uri, pending.state
        );
        let http = Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap();
        let (result, page) = tokio::join!(complete_auth_flow(&http, pending), http.get(url).send());
        assert!(matches!(result, Err(SiwcError::OAuth(e)) if e.contains("access_denied")));
        assert!(page.unwrap().status().is_success());
    }

    #[tokio::test]
    async fn registration_uses_saved_name_without_injecting_parameters() {
        let pending = start_auth_flow(AuthFlowRequest {
            host_id: "test".into(),
            oauth_name: "Studio & lab".into(),
            existing: None,
            force_consent: false,
        })
        .await
        .unwrap();
        let url = Url::parse(&pending.authorize_url).unwrap();
        let params: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(params["agent_name_hint"], "Studio & lab");
        assert_eq!(params["client_id"], "dynamic_agent_client");
    }

    #[tokio::test]
    async fn cancellation_disallows_commit_and_does_not_affect_retry() {
        let attempts = SignIns::default();
        let result = attempts
            .run("first".into(), async {
                assert!(!attempts.cancel("wrong").await);
                assert!(attempts.cancel("first").await);
                Ok("late profile")
            })
            .await
            .unwrap();
        assert_eq!(result, None);
        let retry = attempts
            .run("second".into(), async {
                assert!(!attempts.cancel("first").await);
                Ok("fresh profile")
            })
            .await
            .unwrap();
        assert_eq!(retry, Some("fresh profile"));
    }

    #[tokio::test]
    async fn cancel_interrupts_wait_and_blocks_overlapping_login() {
        let attempts = SignIns::default();
        let (ready, started) = oneshot::channel();
        let waiting = attempts.run("one".into(), async {
            ready.send(()).unwrap();
            std::future::pending::<Result<(), String>>().await
        });
        let cancel = async {
            started.await.unwrap();
            assert!(attempts.run("two".into(), async { Ok(()) }).await.is_err());
            assert!(attempts.cancel("one").await);
        };
        let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(waiting, cancel)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), None);
    }
}
