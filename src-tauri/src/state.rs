use crate::models::{
    AccountHealth, AccountProfile, AppConfig, DashboardSnapshot, PublicAccount, RoutingStrategy,
    UsageEvent, WindowUsage, CHATGPT_USAGE_SETTINGS_URL,
};
use crate::siwc::{
    fetch_models, is_terminal_refresh_error, refresh_account_tokens, RefreshLocks, SiwcError,
};
use crate::storage::{Store, UsageLedger};
use chrono::{Duration, Utc};
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct AppState {
    pub store: Store,
    pub http: Client,
    pub config: RwLock<AppConfig>,
    pub accounts: RwLock<Vec<AccountProfile>>,
    usage: tokio::sync::Mutex<UsageLedger>,
    pub refresh_locks: RefreshLocks,
    pub sign_ins: crate::siwc::SignIns,
    pub rr_cursor: AtomicUsize,
    pub proxy_running: AtomicBool,
}

impl AppState {
    pub fn init() -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        Self::from_store(Store::open_default()?)
    }

    pub(crate) fn from_store(store: Store) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let config = store.load_or_init_config()?;
        let accounts = store.load_accounts()?;
        let usage = store.load_usage()?;
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(180))
            .build()?;

        Ok(Arc::new(Self {
            store,
            http,
            config: RwLock::new(config),
            accounts: RwLock::new(accounts),
            usage: tokio::sync::Mutex::new(usage),
            refresh_locks: RefreshLocks::default(),
            sign_ins: crate::siwc::SignIns::default(),
            rr_cursor: AtomicUsize::new(0),
            proxy_running: AtomicBool::new(false),
        }))
    }

    pub async fn snapshot(&self) -> DashboardSnapshot {
        let cfg = self.config.read().await.clone();
        let accounts = self.accounts.read().await.clone();
        let mut ledger = self.usage.lock().await;
        let usage_map = ledger.summaries(Utc::now());

        let mut total_5h = WindowUsage::default();
        let mut total_7d = WindowUsage::default();

        let public_accounts: Vec<PublicAccount> = accounts
            .into_iter()
            .map(|acc| {
                let u = usage_map.get(&acc.id).cloned().unwrap_or_default();
                total_5h.merge(&u.window_5h, u64::saturating_add);
                total_7d.merge(&u.window_7d, u64::saturating_add);
                let is_active = cfg.active_account_id.as_deref() == Some(acc.id.as_str());
                PublicAccount {
                    label: cfg.account_labels.get(&acc.id).cloned(),
                    id: acc.id,
                    client_id: acc.client_id,
                    email: acc.email,
                    name: acc.name,
                    picture: acc.picture,
                    expires_at: acc.expires_at,
                    scopes: acc.scopes,
                    plan_usage_enabled: acc.plan_usage_enabled,
                    health: acc.health,
                    last_error: acc.last_error,
                    cooldown_until: acc.cooldown_until,
                    models: acc.models,
                    is_active,
                    usage: u,
                    updated_at: acc.updated_at,
                }
            })
            .collect();

        DashboardSnapshot {
            cache_affinity: cfg.cache_affinity,
            oauth_name: cfg.oauth_name,
            proxy_base_url: format!("http://127.0.0.1:{}/v1", cfg.proxy_port),
            proxy_api_key: cfg.proxy_api_key,
            proxy_running: self.proxy_running.load(Ordering::Relaxed),
            host_id: cfg.ext_agent_host_id,
            routing_strategy: cfg.routing_strategy,
            auto_failover: cfg.auto_failover,
            active_account_id: cfg.active_account_id,
            accounts: public_accounts,
            total_usage_5h: total_5h,
            total_usage_7d: total_7d,
            usage_settings_url: CHATGPT_USAGE_SETTINGS_URL.to_string(),
        }
    }

    pub async fn upsert_account(&self, mut profile: AccountProfile) -> Result<(), String> {
        let mut accounts = self.accounts.write().await;
        if let Some(slot) = accounts
            .iter_mut()
            .find(|a| a.id == profile.id || a.client_id == profile.client_id)
        {
            // A returning registration keeps its local label, pin and usage history.
            profile.id = slot.id.clone();
            profile.created_at = slot.created_at;
            *slot = profile.clone();
        } else {
            accounts.push(profile.clone());
        }
        self.store
            .save_accounts(&accounts)
            .map_err(|e| e.to_string())?;
        drop(accounts);

        let mut cfg = self.config.write().await;
        if cfg.active_account_id.is_none() {
            cfg.active_account_id = Some(profile.id);
            self.store.save_config(&cfg).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Returns an ordered list of candidate account IDs for routing a request.
    pub async fn select_candidate_accounts(&self, key: Option<&str>) -> Vec<String> {
        let cfg = self.config.read().await.clone();
        let accounts = self.accounts.read().await.clone();
        let now = Utc::now();

        let mut routable: Vec<&AccountProfile> =
            accounts.iter().filter(|a| a.is_routable(now)).collect();
        if routable.is_empty() {
            return Vec::new();
        }

        match cfg.routing_strategy {
            RoutingStrategy::Pinned => {
                if let Some(active_id) = &cfg.active_account_id {
                    if let Some(pos) = routable.iter().position(|a| &a.id == active_id) {
                        let pinned = routable.remove(pos);
                        routable.insert(0, pinned);
                    }
                }
            }
            RoutingStrategy::RoundRobin => {
                if let Some(key) = key.filter(|k| cfg.cache_affinity && !k.trim().is_empty()) {
                    // Rendezvous hashing keeps other sessions stable during cooldowns.
                    routable.sort_by_cached_key(|a| {
                        Sha256::new()
                            .chain_update(key)
                            .chain_update([0])
                            .chain_update(&a.id)
                            .finalize()
                    });
                } else {
                    let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % routable.len();
                    routable.rotate_left(idx);
                }
            }
            RoutingStrategy::LeastUsed => {
                let mut ledger = self.usage.lock().await;
                let usage = ledger.summaries(now);
                routable.sort_by_key(|a| {
                    usage
                        .get(&a.id)
                        .map(|u| u.window_5h.total_tokens)
                        .unwrap_or(0)
                });
            }
        }

        if cfg.auto_failover {
            routable.into_iter().map(|a| a.id.clone()).collect()
        } else {
            routable.into_iter().take(1).map(|a| a.id.clone()).collect()
        }
    }

    /// Ensures the given account has a fresh access token, using a single-flight lock so
    /// concurrent proxy requests never race and trigger refresh_token_reused.
    pub async fn ensure_fresh_access_token(&self, account_id: &str) -> Result<String, SiwcError> {
        let lock = self.refresh_locks.lock_for(account_id).await;
        let _guard = lock.lock().await;

        let current = {
            let accounts = self.accounts.read().await;
            accounts
                .iter()
                .find(|a| a.id == account_id)
                .cloned()
                .ok_or_else(|| SiwcError::OAuth("Account not found".to_string()))?
        };

        let now = Utc::now();
        if current.expires_at > now + Duration::seconds(120) {
            return Ok(current.access_token);
        }

        match refresh_account_tokens(&self.http, &current).await {
            Ok(updated) => {
                let token = updated.access_token.clone();
                let mut accounts = self.accounts.write().await;
                if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
                    *slot = updated;
                }
                let _ = self.store.save_accounts(&accounts);
                Ok(token)
            }
            Err(SiwcError::RefreshFailed { code, message }) => {
                let mut accounts = self.accounts.write().await;
                if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
                    if is_terminal_refresh_error(&code) {
                        slot.health = AccountHealth::Revoked;
                        slot.refresh_token = None;
                    } else {
                        slot.health = AccountHealth::RefreshError;
                    }
                    slot.last_error = Some(format!("{}: {}", code, message));
                    slot.updated_at = Utc::now();
                }
                let _ = self.store.save_accounts(&accounts);
                Err(SiwcError::RefreshFailed { code, message })
            }
            Err(e) => Err(e),
        }
    }

    pub async fn refresh_models_for(&self, account_id: &str) -> Result<(), String> {
        let token = self
            .ensure_fresh_access_token(account_id)
            .await
            .map_err(|e| e.to_string())?;
        let models = fetch_models(&self.http, &token)
            .await
            .map_err(|e| e.to_string())?;

        let mut accounts = self.accounts.write().await;
        if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
            slot.models = models;
            slot.updated_at = Utc::now();
            if slot.health == AccountHealth::RateLimited
                && slot.cooldown_until.map(|t| Utc::now() >= t).unwrap_or(true)
            {
                slot.health = AccountHealth::Ready;
                slot.cooldown_until = None;
            }
        }
        self.store
            .save_accounts(&accounts)
            .map_err(|e| e.to_string())
    }

    pub async fn mark_account_health(
        &self,
        account_id: &str,
        status_code: u16,
        error_code: Option<&str>,
        message: Option<String>,
    ) {
        let mut accounts = self.accounts.write().await;
        if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
            let now = Utc::now();
            match (status_code, error_code) {
                (429, _) | (_, Some("subscription_sharing_usage_limit_exceeded")) => {
                    slot.health = AccountHealth::RateLimited;
                    slot.cooldown_until = Some(now + Duration::minutes(15));
                    slot.last_error = message.or_else(|| {
                        Some("Usage limit reached; check ChatGPT Settings → Usage".to_string())
                    });
                }
                (403, Some("subscription_sharing_user_not_eligible")) => {
                    slot.health = AccountHealth::NotEligible;
                    slot.last_error = message.or_else(|| {
                        Some(
                            "Account or workspace is not eligible for ChatGPT plan usage"
                                .to_string(),
                        )
                    });
                }
                (401, _) => {
                    slot.health = AccountHealth::Revoked;
                    slot.last_error = message.or_else(|| {
                        Some("Session unauthorized or revoked; sign in again".to_string())
                    });
                }
                _ => {
                    if let Some(msg) = message {
                        slot.last_error = Some(msg);
                    }
                }
            }
            slot.updated_at = now;
        }
        let _ = self.store.save_accounts(&accounts);
    }

    pub async fn clear_cooldown_if_ready(&self, account_id: &str) {
        let mut accounts = self.accounts.write().await;
        if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
            if slot.health == AccountHealth::RateLimited {
                slot.health = AccountHealth::Ready;
                slot.cooldown_until = None;
                slot.last_error = None;
                slot.updated_at = Utc::now();
                let _ = self.store.save_accounts(&accounts);
            }
        }
    }

    pub async fn record_usage(&self, event: UsageEvent) {
        let mut ledger = self.usage.lock().await;
        if let Err(e) = self.store.append_usage(&event) {
            tracing::warn!("Usage recorded in memory only: {e}");
        }
        ledger.record(event, Utc::now());
    }

    pub async fn clear_usage_metrics(&self) -> Result<(), String> {
        let mut ledger = self.usage.lock().await;
        self.store
            .clear_usage_journal()
            .map_err(|e| e.to_string())?;
        ledger.clear();
        Ok(())
    }
}
