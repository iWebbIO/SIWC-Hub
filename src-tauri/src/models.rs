use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const SIWC_ISSUER: &str = "https://auth.openai.com";
pub const SIWC_AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const SIWC_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const SIWC_REVOKE_URL: &str = "https://auth.openai.com/api/accounts/oauth/revoke";
pub const SIWC_JWKS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";
pub const SIWC_RESOURCE: &str = "https://api.openai.com/v1";
pub const SIWC_DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const SIWC_AGENT_NAME_HINT: &str = "SIWC Hub";
pub fn default_oauth_name() -> String {
    SIWC_AGENT_NAME_HINT.to_owned()
}
pub const SIWC_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SIWC_FULL_SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const CHATGPT_USAGE_SETTINGS_URL: &str = "https://chatgpt.com/settings/usage";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    Pinned,
    RoundRobin,
    LeastUsed,
}

impl Default for RoutingStrategy {
    fn default() -> Self {
        Self::RoundRobin
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub cache_affinity: bool,
    #[serde(default = "default_oauth_name")]
    pub oauth_name: String,
    #[serde(default)]
    pub account_labels: HashMap<String, String>,
    pub ext_agent_host_id: String,
    pub proxy_port: u16,
    pub proxy_api_key: String,
    pub routing_strategy: RoutingStrategy,
    pub auto_failover: bool,
    pub active_account_id: Option<String>,
    /// Closing the window keeps the local API running in the tray.
    #[serde(default = "yes")]
    pub run_in_background: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccountHealth {
    Ready,
    NoPlanScope,
    RateLimited,
    NotEligible,
    Revoked,
    RefreshError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub slug: String,
    pub display_name: String,
}

/// Stored on disk with 0600 permissions; NEVER serialized to the WebView.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountProfile {
    pub id: String,
    pub client_id: String,
    pub issuer: String,
    pub subject: String,
    pub email: String,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub expires_at: DateTime<Utc>,
    pub earliest_refresh_at: Option<DateTime<Utc>>,
    pub scopes: Vec<String>,
    pub plan_usage_enabled: bool,
    #[serde(deserialize_with = "known_health")]
    pub health: AccountHealth,
    pub last_error: Option<String>,
    /// When a blocked account may be tried again.
    pub cooldown_until: Option<DateTime<Utc>>,
    pub models: Vec<ModelInfo>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Consecutive refusals; drives the backoff and resets on a success.
    #[serde(default)]
    pub failures: u32,
    /// When the current block began, so an older request cannot lift it.
    #[serde(default)]
    pub blocked_at: Option<DateTime<Utc>>,
    /// End of the current rate-limit pause. Only time clears it: no error,
    /// success or new sign-in may cut it short.
    #[serde(default)]
    pub limited_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub refreshed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub models_fetched_at: Option<DateTime<Utc>>,
}

/// A value written by a newer version must not stop the app from starting.
fn known_health<'de, D: serde::Deserializer<'de>>(d: D) -> Result<AccountHealth, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value).unwrap_or(AccountHealth::RefreshError))
}

/// What routing may do with an account right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Ready,
    Waiting(DateTime<Utc>),
    SignIn,
    NoPlan,
}

/// A rate-limited account is sent nothing for this long, then used normally.
pub const LIMIT_PAUSE_SECONDS: i64 = 60 * 60;
const AUTH_BACKOFF: [i64; 5] = [30, 2 * 60, 10 * 60, 30 * 60, 60 * 60];

impl AccountProfile {
    pub fn paused(&self, now: DateTime<Utc>) -> bool {
        self.limited_until.is_some_and(|until| until > now)
    }

    pub fn availability(&self, now: DateTime<Utc>) -> Availability {
        if !self.plan_usage_enabled {
            return Availability::NoPlan;
        }
        if let Some(until) = self.limited_until.filter(|_| self.paused(now)) {
            if self.health != AccountHealth::Revoked {
                return Availability::Waiting(until);
            }
        }
        match self.health {
            AccountHealth::Ready => Availability::Ready,
            AccountHealth::NoPlanScope => Availability::NoPlan,
            AccountHealth::Revoked => Availability::SignIn,
            AccountHealth::RateLimited
            | AccountHealth::NotEligible
            | AccountHealth::RefreshError => match self.cooldown_until {
                Some(until) if until > now => Availability::Waiting(until),
                _ => Availability::Ready,
            },
        }
    }

    /// Return a block whose time has passed to Ready, so what is shown and
    /// stored matches what routing does. Sends nothing. `failures` survives
    /// until a request succeeds.
    pub fn settle(&mut self, now: DateTime<Utc>) -> bool {
        if self.health == AccountHealth::Ready || self.availability(now) != Availability::Ready {
            return false;
        }
        self.health = AccountHealth::Ready;
        self.cooldown_until = None;
        self.last_error = None;
        self.updated_at = now;
        true
    }

    /// Whether a request that began at `started` predates the current block.
    pub fn predates_block(&self, started: DateTime<Utc>) -> bool {
        self.health != AccountHealth::Ready && self.blocked_at.is_some_and(|at| started < at)
    }

    fn block(
        &mut self,
        health: AccountHealth,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
        message: String,
    ) {
        // Trouble of another kind does not replace a running pause.
        if health != AccountHealth::RateLimited && self.paused(now) {
            self.last_error = Some(message);
            self.updated_at = now;
            return;
        }
        self.health = health;
        self.blocked_at = Some(now);
        self.cooldown_until = Some(until);
        self.last_error = Some(message);
        self.updated_at = now;
    }

    /// A rate limit of any kind. Refusals of requests already in flight do
    /// not push the end of the pause further out.
    pub fn on_rate_limit(&mut self, now: DateTime<Utc>, started: DateTime<Utc>, message: String) {
        if self.health == AccountHealth::RateLimited && self.predates_block(started) {
            return;
        }
        let until = now + Duration::seconds(LIMIT_PAUSE_SECONDS);
        self.limited_until = Some(until);
        self.block(AccountHealth::RateLimited, now, until, message);
    }

    pub fn on_not_eligible(&mut self, now: DateTime<Utc>, message: String) {
        // Workspace settings change; look again later rather than never.
        self.block(
            AccountHealth::NotEligible,
            now,
            now + Duration::hours(6),
            message,
        );
    }

    /// Credentials could not be used for now. They are kept and retried.
    pub fn on_auth_trouble(&mut self, now: DateTime<Utc>, message: String) {
        self.failures = self.failures.saturating_add(1);
        let step = (self.failures.saturating_sub(1) as usize).min(AUTH_BACKOFF.len() - 1);
        let until = now + Duration::seconds(AUTH_BACKOFF[step]);
        self.block(AccountHealth::RefreshError, now, until, message);
    }

    pub fn require_sign_in(&mut self, now: DateTime<Utc>, message: String) {
        self.health = AccountHealth::Revoked;
        self.cooldown_until = None;
        self.blocked_at = Some(now);
        self.last_error = Some(message);
        self.updated_at = now;
    }

    /// A response completed. Returns whether anything changed.
    pub fn on_success(&mut self, now: DateTime<Utc>, started: DateTime<Utc>) -> bool {
        if matches!(
            self.health,
            AccountHealth::Revoked | AccountHealth::NoPlanScope
        ) || self.paused(now)
            || self.predates_block(started)
            || (self.health == AccountHealth::Ready && self.failures == 0)
        {
            return false;
        }
        self.health = AccountHealth::Ready;
        self.failures = 0;
        self.blocked_at = None;
        self.cooldown_until = None;
        self.last_error = None;
        self.updated_at = now;
        true
    }

    /// Bring states written by earlier versions up to date. They disconnected
    /// an account for any 401, including an access token that had merely
    /// expired; anything still holding a refresh token deserves a try.
    pub fn repair(&mut self) {
        match (&self.health, &self.refresh_token) {
            (AccountHealth::Revoked, Some(_)) => {
                self.health = AccountHealth::RefreshError;
                self.cooldown_until = None;
                self.blocked_at = None;
            }
            (AccountHealth::RefreshError, None) if self.expires_at <= Utc::now() => {
                self.health = AccountHealth::Revoked;
                self.cooldown_until = None;
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageEvent {
    pub timestamp: DateTime<Utc>,
    pub account_id: String,
    pub model: String,
    pub endpoint: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    // Older journals used zero for both missing telemetry and genuine misses.
    pub cache_read_reported: Option<bool>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub status_code: u16,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowUsage {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub missing_usage: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub rate_limit_hits: u64,
    pub errors: u64,
}

impl WindowUsage {
    pub fn merge(&mut self, other: &Self, op: fn(u64, u64) -> u64) {
        macro_rules! combine {
            ($($field:ident),+) => { $(self.$field = op(self.$field, other.$field);)+ };
        }
        combine!(
            requests,
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_read_input_tokens,
            cache_write_tokens,
            cache_write_input_tokens,
            missing_usage,
            reasoning_tokens,
            total_tokens,
            rate_limit_hits,
            errors
        );
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountUsageSummary {
    pub window_5h: WindowUsage,
    pub window_7d: WindowUsage,
    pub all_time: WindowUsage,
    pub by_model: HashMap<String, u64>,
    pub last_request_at: Option<DateTime<Utc>>,
}

/// Safe projection sent to the Tauri frontend (tokens are stripped).
#[derive(Debug, Clone, Serialize)]
pub struct PublicAccount {
    pub label: Option<String>,
    pub id: String,
    pub client_id: String,
    pub email: String,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub scopes: Vec<String>,
    pub plan_usage_enabled: bool,
    pub health: AccountHealth,
    pub last_error: Option<String>,
    pub cooldown_until: Option<DateTime<Utc>>,
    pub models: Vec<ModelInfo>,
    pub is_active: bool,
    pub usage: AccountUsageSummary,
    pub updated_at: DateTime<Utc>,
    pub availability: &'static str,
}

/// Whether the pool as a whole can serve a request.
#[derive(Debug, Clone, Serialize)]
pub struct PoolStatus {
    /// "ready", "limited", "unavailable" or "empty".
    pub status: &'static str,
    /// The earliest time a blocked account is tried again.
    pub retry_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardSnapshot {
    pub cache_affinity: bool,
    pub oauth_name: String,
    pub proxy_base_url: String,
    pub proxy_api_key: String,
    pub proxy_running: bool,
    pub host_id: String,
    pub routing_strategy: RoutingStrategy,
    pub auto_failover: bool,
    pub active_account_id: Option<String>,
    pub accounts: Vec<PublicAccount>,
    pub total_usage_5h: WindowUsage,
    pub total_usage_7d: WindowUsage,
    pub usage_settings_url: String,
    pub proxy_port: u16,
    pub proxy_error: Option<String>,
    pub storage_error: Option<String>,
    pub notice: Option<String>,
    pub active_requests: usize,
    pub run_in_background: bool,
    pub pool: PoolStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(now: DateTime<Utc>) -> AccountProfile {
        serde_json::from_value(serde_json::json!({
            "id":"a","client_id":"a","issuer":"t","subject":"t","email":"t","id_token":"",
            "access_token":"x","refresh_token":"r","token_type":"Bearer","expires_at":now,
            "scopes":[],"plan_usage_enabled":true,"health":"ready","models":[],
            "created_at":now,"updated_at":now
        }))
        .unwrap()
    }

    #[test]
    fn a_limited_account_rests_for_one_hour_then_is_ready() {
        let now = Utc::now();
        let mut a = account(now);
        a.on_rate_limit(now, now, "limit".into());
        let until = now + Duration::hours(1);
        assert_eq!(a.availability(now), Availability::Waiting(until));
        assert!(!a.settle(until - Duration::seconds(1)));
        assert!(a.settle(until));
        assert_eq!(a.health, AccountHealth::Ready);
        assert_eq!((a.cooldown_until, a.last_error.as_deref()), (None, None));
    }

    #[test]
    fn requests_in_flight_neither_extend_nor_lift_a_pause() {
        let now = Utc::now();
        let early = now - Duration::seconds(5);
        let mut a = account(now);
        a.on_rate_limit(now, early, "limit".into());
        a.on_rate_limit(now + Duration::seconds(9), early, "limit".into());
        assert_eq!(a.cooldown_until, Some(now + Duration::hours(1)));
        assert!(!a.on_success(now, early));
        assert_eq!(a.health, AccountHealth::RateLimited);
    }

    #[test]
    fn stored_data_from_other_versions_still_loads_and_is_repaired() {
        let now = Utc::now();
        let mut value = serde_json::to_value(account(now)).unwrap();
        value["health"] = "something_new".into();
        let a: AccountProfile = serde_json::from_value(value).unwrap();
        assert_eq!(a.health, AccountHealth::RefreshError);
        let mut wrongly_revoked = account(now);
        wrongly_revoked.health = AccountHealth::Revoked;
        wrongly_revoked.repair();
        assert_eq!(wrongly_revoked.health, AccountHealth::RefreshError);
        let mut dead = account(now - Duration::hours(1));
        dead.health = AccountHealth::RefreshError;
        dead.refresh_token = None;
        dead.repair();
        assert_eq!(dead.availability(now), Availability::SignIn);
    }
}
