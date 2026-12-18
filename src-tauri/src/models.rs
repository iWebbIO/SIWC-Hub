use chrono::{DateTime, Utc};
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
    pub health: AccountHealth,
    pub last_error: Option<String>,
    pub cooldown_until: Option<DateTime<Utc>>,
    pub models: Vec<ModelInfo>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AccountProfile {
    pub fn is_routable(&self, now: DateTime<Utc>) -> bool {
        if !self.plan_usage_enabled {
            return false;
        }
        match self.health {
            AccountHealth::Ready => true,
            AccountHealth::RateLimited => self
                .cooldown_until
                .map(|until| now >= until)
                .unwrap_or(false),
            _ => false,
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
}
