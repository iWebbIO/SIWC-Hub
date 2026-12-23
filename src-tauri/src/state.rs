use crate::models::{
    AccountHealth, AccountProfile, AccountUsageSummary, AppConfig, Availability, DashboardSnapshot,
    PoolStatus, PublicAccount, RoutingStrategy, UsageEvent, WindowUsage,
    CHATGPT_USAGE_SETTINGS_URL, SIWC_PLAN_SCOPE, SIWC_RESOURCE, SIWC_REVOKE_URL, SIWC_TOKEN_URL,
};
use crate::siwc::{
    fetch_models, is_terminal_refresh_error, refresh_account_tokens, revoke_account, RefreshLocks,
    SiwcError,
};
use crate::storage::{Store, UsageLedger};
use chrono::{DateTime, Duration, Utc};
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, RwLock};

/// OpenAI's addresses. Tests point these at local fixtures.
pub struct Endpoints {
    pub responses: String,
    pub models: String,
    pub token: String,
    pub revoke: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            responses: format!("{SIWC_RESOURCE}/responses"),
            models: format!("{SIWC_RESOURCE}/models"),
            token: SIWC_TOKEN_URL.to_owned(),
            revoke: SIWC_REVOKE_URL.to_owned(),
        }
    }
}

/// Why an account has no token to offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("Reconnect the ChatGPT account in SIWC Hub")]
    SignIn,
    #[error("Could not refresh the ChatGPT session; it will be retried")]
    Temporary,
}

/// What an upstream refusal says about the account that received it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    RateLimited,
    Auth,
    NotEligible,
}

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
    pub proxy_error: Mutex<Option<String>>,
    pub port_changed: Notify,
    pub active_requests: AtomicUsize,
    storage_error: Mutex<Option<String>>,
    pub notice: Mutex<Option<String>>,
    pub endpoints: Endpoints,
    /// Held for the life of the process; see `Store::lock`.
    _owner: Option<std::fs::File>,
}

impl AppState {
    pub fn init() -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let store = Store::open_default()?;
        let owner = store.lock()?;
        store.remove_stale_temp_files();
        Self::build(store, Endpoints::default(), Some(owner))
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        store: Store,
        endpoints: Endpoints,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        Self::build(store, endpoints, None)
    }

    fn build(
        store: Store,
        endpoints: Endpoints,
        owner: Option<std::fs::File>,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let config = store.load_or_init_config()?;
        let mut accounts = store.load_accounts()?;
        accounts.iter_mut().for_each(AccountProfile::repair);
        let usage = store.load_usage().unwrap_or_else(|e| {
            tracing::error!("Usage history could not be read: {e}");
            UsageLedger::default()
        });
        let http = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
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
            proxy_error: Mutex::new(None),
            port_changed: Notify::new(),
            active_requests: AtomicUsize::new(0),
            storage_error: Mutex::new(None),
            notice: Mutex::new(None),
            endpoints,
            _owner: owner,
        }))
    }

    /// Write accounts to disk. Memory stays authoritative: a failure is shown
    /// and retried by `maintain`, because a rotated refresh token exists
    /// nowhere else.
    fn persist(&self, accounts: &[AccountProfile]) -> Result<(), String> {
        let result = self.store.save_accounts(accounts).map_err(|e| {
            tracing::error!("Could not save accounts: {e}");
            format!("Could not save account data: {e}")
        });
        *self.storage_error.lock().unwrap() = result.clone().err();
        result
    }

    async fn settle(&self) {
        let now = Utc::now();
        let mut accounts = self.accounts.write().await;
        let mut changed = false;
        for account in accounts.iter_mut() {
            changed |= account.settle(now);
        }
        if changed {
            let _ = self.persist(&accounts);
        }
    }

    /// Whether anything can serve a request, and when a blocked account is next
    /// allowed to.
    pub async fn pool_status(&self) -> PoolStatus {
        pool_status(&self.accounts.read().await, Utc::now())
    }

    pub async fn snapshot(&self) -> DashboardSnapshot {
        self.settle().await;
        let cfg = self.config.read().await.clone();
        let accounts = self.accounts.read().await.clone();
        let now = Utc::now();
        let pool = pool_status(&accounts, now);
        let usage_map = self.usage.lock().await.summaries(now).clone();

        let mut total_5h = WindowUsage::default();
        let mut total_7d = WindowUsage::default();

        let public_accounts: Vec<PublicAccount> = accounts
            .into_iter()
            .map(|acc| {
                let u: AccountUsageSummary = usage_map.get(&acc.id).cloned().unwrap_or_default();
                total_5h.merge(&u.window_5h, u64::saturating_add);
                total_7d.merge(&u.window_7d, u64::saturating_add);
                let is_active = cfg.active_account_id.as_deref() == Some(acc.id.as_str());
                let availability = match acc.availability(now) {
                    Availability::Ready => "ready",
                    Availability::Waiting(_) => "waiting",
                    Availability::SignIn => "sign_in_required",
                    Availability::NoPlan => "unavailable",
                };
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
                    availability,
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
            proxy_port: cfg.proxy_port,
            proxy_error: self.proxy_error.lock().unwrap().clone(),
            storage_error: self.storage_error.lock().unwrap().clone(),
            notice: self.notice.lock().unwrap().clone(),
            active_requests: self.active_requests.load(Ordering::Relaxed),
            run_in_background: cfg.run_in_background,
            pool,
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
            // Signing in again does not refill a quota.
            profile.limited_until = slot.limited_until;
            if slot.paused(Utc::now()) && profile.health == AccountHealth::Ready {
                profile.health = AccountHealth::RateLimited;
                profile.cooldown_until = slot.limited_until;
                profile.blocked_at = slot.blocked_at;
                profile.last_error = slot.last_error.clone();
            }
            if profile.models.is_empty() {
                profile.models = slot.models.clone();
                profile.models_fetched_at = slot.models_fetched_at;
            }
            *slot = profile.clone();
        } else {
            accounts.push(profile.clone());
        }
        self.persist(&accounts)?;
        drop(accounts);

        let mut cfg = self.config.write().await;
        if cfg.active_account_id.is_none() {
            cfg.active_account_id = Some(profile.id);
            self.store.save_config(&cfg).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Remove an account and ask OpenAI to revoke it.
    pub async fn sign_out(&self, account_id: &str) -> Result<(), String> {
        // Wait out a refresh, so the token revoked is the one that is current.
        let lock = self.refresh_locks.lock_for(account_id).await;
        let guard = lock.lock().await;
        let removed = {
            let mut accounts = self.accounts.write().await;
            let idx = accounts
                .iter()
                .position(|a| a.id == account_id)
                .ok_or_else(|| "Account not found".to_string())?;
            let mut next = accounts.clone();
            let removed = next.remove(idx);
            self.persist(&next)?;
            // The backup still holds the removed account's tokens.
            self.store.discard_account_backup();
            *accounts = next;
            removed
        };
        drop(guard);

        let mut cfg = self.config.write().await;
        cfg.account_labels.remove(account_id);
        if cfg.active_account_id.as_deref() == Some(account_id) {
            cfg.active_account_id = self.accounts.read().await.first().map(|a| a.id.clone());
        }
        let saved = self.store.save_config(&cfg);
        drop(cfg);
        if !revoke_account(&self.http, &self.endpoints.revoke, &removed).await {
            *self.notice.lock().unwrap() = Some(format!(
                "Signed out of {} on this device, but OpenAI could not be reached to revoke \
                 access. You can remove it in ChatGPT settings.",
                removed.email
            ));
        }
        saved.map_err(|e| e.to_string())
    }

    /// The accounts to try for a request, in order. A rate-limited account is
    /// not among them until its pause is over.
    pub async fn select_candidate_accounts(
        &self,
        key: Option<&str>,
        model: Option<&str>,
    ) -> Vec<String> {
        self.settle().await;
        let cfg = self.config.read().await.clone();
        let accounts = self.accounts.read().await.clone();
        let now = Utc::now();

        let mut routable: Vec<&AccountProfile> = accounts
            .iter()
            .filter(|a| a.availability(now) == Availability::Ready)
            .collect();
        if let Some(model) = model {
            let lists = |a: &&AccountProfile| a.models.iter().any(|m| m.slug == model);
            if routable.iter().any(lists) {
                routable.retain(lists);
            }
        }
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
                    usage.get(&a.id).map_or((0, 0), |u| {
                        (u.window_5h.total_tokens, u.window_7d.total_tokens)
                    })
                });
            }
        }

        let take = if cfg.auto_failover { routable.len() } else { 1 };
        routable
            .into_iter()
            .take(take)
            .map(|a| a.id.clone())
            .collect()
    }

    pub async fn ensure_fresh_access_token(
        self: &Arc<Self>,
        account_id: &str,
    ) -> Result<String, TokenError> {
        self.token(account_id, None).await
    }

    /// A token to use. `rejected` names one OpenAI refused, forcing a refresh
    /// unless another request already replaced it.
    pub async fn token(
        self: &Arc<Self>,
        account_id: &str,
        rejected: Option<String>,
    ) -> Result<String, TokenError> {
        let state = self.clone();
        let id = account_id.to_owned();
        // A separate task: a client that hangs up must not abandon a refresh
        // after OpenAI has already spent the old refresh token.
        tokio::spawn(async move { state.refresh(&id, rejected).await })
            .await
            .unwrap_or(Err(TokenError::Temporary))
    }

    async fn refresh(&self, id: &str, rejected: Option<String>) -> Result<String, TokenError> {
        let lock = self.refresh_locks.lock_for(id).await;
        let _guard = lock.lock().await;

        let current = self
            .accounts
            .read()
            .await
            .iter()
            .find(|a| a.id == id)
            .cloned()
            .ok_or(TokenError::SignIn)?;
        let now = Utc::now();
        match &rejected {
            Some(token) if *token != current.access_token => return Ok(current.access_token),
            None if current.expires_at > now + Duration::seconds(120) => {
                return Ok(current.access_token)
            }
            _ => {}
        }
        if current.health == AccountHealth::Revoked {
            return Err(TokenError::SignIn);
        }
        // A token that is merely close to expiry still works if refreshing fails.
        let usable = rejected.is_none() && current.expires_at > now;
        // One outage counts once: callers queued behind a failure do not repeat it.
        if current.health == AccountHealth::RefreshError
            && current.cooldown_until.is_some_and(|until| until > now)
        {
            return if usable {
                Ok(current.access_token)
            } else {
                Err(TokenError::Temporary)
            };
        }

        let result = refresh_account_tokens(&self.http, &self.endpoints.token, &current).await;
        let now = Utc::now();
        let mut accounts = self.accounts.write().await;
        let slot = accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or(TokenError::SignIn)?;
        // Reconnected while we waited: those credentials win.
        if slot.access_token != current.access_token {
            return Ok(slot.access_token.clone());
        }
        let outcome = match result {
            Ok(new) => {
                slot.access_token = new.access_token.clone();
                slot.expires_at = new.expires_at;
                slot.earliest_refresh_at = new.earliest_refresh_at;
                if let Some(token) = new.refresh_token {
                    slot.refresh_token = Some(token);
                }
                if let Some(token) = new.id_token {
                    slot.id_token = token;
                }
                if let Some(scopes) = new.scopes {
                    slot.plan_usage_enabled = scopes.iter().any(|s| s == SIWC_PLAN_SCOPE);
                    slot.scopes = scopes;
                }
                slot.refreshed_at = Some(now);
                slot.updated_at = now;
                if !slot.plan_usage_enabled {
                    slot.health = AccountHealth::NoPlanScope;
                } else if slot.health == AccountHealth::NoPlanScope
                    || (slot.health == AccountHealth::RefreshError && rejected.is_none())
                {
                    slot.health = AccountHealth::Ready;
                    slot.cooldown_until = None;
                    slot.last_error = None;
                }
                Ok(new.access_token)
            }
            Err(SiwcError::RefreshFailed { code, message }) if is_terminal_refresh_error(&code) => {
                tracing::warn!("A ChatGPT session ended ({code})");
                slot.refresh_token = None;
                if usable {
                    slot.last_error = Some("Sign in again before this session expires.".into());
                    Ok(current.access_token)
                } else {
                    slot.require_sign_in(now, format!("{code}: {message}"));
                    Err(TokenError::SignIn)
                }
            }
            Err(error) => {
                tracing::warn!("Token refresh failed: {error}");
                if usable {
                    Ok(current.access_token)
                } else {
                    slot.on_auth_trouble(now, error.to_string());
                    Err(TokenError::Temporary)
                }
            }
        };
        let _ = self.persist(&accounts);
        outcome
    }

    pub async fn refresh_models_for(self: &Arc<Self>, account_id: &str) -> Result<(), String> {
        let paused = self
            .accounts
            .read()
            .await
            .iter()
            .any(|a| a.id == account_id && a.paused(Utc::now()));
        if paused {
            return Err("This account is rate limited and is left alone for an hour.".into());
        }
        let result = async {
            let token = self
                .ensure_fresh_access_token(account_id)
                .await
                .map_err(|e| e.to_string())?;
            let models = fetch_models(&self.http, &self.endpoints.models, &token)
                .await
                .map_err(|e| e.to_string())?;
            if models.is_empty() {
                return Err("OpenAI listed no models for this account.".to_string());
            }
            Ok(models)
        }
        .await;

        let now = Utc::now();
        let mut accounts = self.accounts.write().await;
        if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
            match &result {
                Ok(models) => {
                    slot.models = models.clone();
                    slot.models_fetched_at = Some(now);
                    slot.updated_at = now;
                }
                // Keep the old list and ask again in an hour.
                Err(_) => slot.models_fetched_at = Some(now - Duration::hours(23)),
            }
        }
        self.persist(&accounts)?;
        result.map(|_| ())
    }

    /// Record what a refusal means for the account that received it.
    pub async fn refused(
        &self,
        account_id: &str,
        refusal: Refusal,
        started: DateTime<Utc>,
        message: &str,
    ) {
        let now = Utc::now();
        let message: String = message.chars().take(300).collect();
        let mut accounts = self.accounts.write().await;
        if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
            match refusal {
                Refusal::RateLimited => slot.on_rate_limit(now, started, message),
                // Refusals of requests already in flight count once.
                Refusal::Auth if slot.predates_block(started) => return,
                Refusal::Auth => slot.on_auth_trouble(now, message),
                Refusal::NotEligible => slot.on_not_eligible(now, message),
            }
            let _ = self.persist(&accounts);
        }
    }

    /// Checked before every send: a pause may have begun since the request
    /// chose its accounts.
    pub async fn can_send(&self, account_id: &str) -> Result<(), bool> {
        let accounts = self.accounts.read().await;
        let now = Utc::now();
        match accounts.iter().find(|a| a.id == account_id) {
            Some(a) if a.availability(now) == Availability::Ready => Ok(()),
            found => Err(found.is_some_and(|a| a.paused(now))),
        }
    }

    pub async fn succeeded(&self, account_id: &str, started: DateTime<Utc>) {
        let mut accounts = self.accounts.write().await;
        if let Some(slot) = accounts.iter_mut().find(|a| a.id == account_id) {
            if slot.on_success(Utc::now(), started) {
                let _ = self.persist(&accounts);
            }
        }
    }

    /// Periodic upkeep. It never sends a model request.
    pub async fn maintain(self: &Arc<Self>) {
        self.settle().await;
        if self.storage_error.lock().unwrap().is_some() {
            let _ = self.persist(&self.accounts.read().await);
        }
        let now = Utc::now();
        let accounts = self.accounts.read().await.clone();
        for account in accounts {
            if account.availability(now) != Availability::Ready {
                continue;
            }
            // Unused refresh tokens lapse after 30 days; rotate them daily.
            let idle = account.expires_at <= now
                && account.refresh_token.is_some()
                && account
                    .refreshed_at
                    .is_none_or(|at| now - at > Duration::hours(24));
            if idle && self.ensure_fresh_access_token(&account.id).await.is_err() {
                continue;
            }
            let stale = account
                .models_fetched_at
                .is_none_or(|at| now - at > Duration::hours(24));
            if stale {
                if let Err(e) = self.refresh_models_for(&account.id).await {
                    tracing::warn!("Model list not refreshed: {e}");
                }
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

fn pool_status(accounts: &[AccountProfile], now: DateTime<Utc>) -> PoolStatus {
    let mut limited: Option<DateTime<Utc>> = None;
    let mut blocked: Option<DateTime<Utc>> = None;
    for account in accounts {
        match account.availability(now) {
            Availability::Ready => {
                return PoolStatus {
                    status: "ready",
                    retry_at: None,
                }
            }
            Availability::Waiting(until) => {
                let slot = if account.health == AccountHealth::RateLimited {
                    &mut limited
                } else {
                    &mut blocked
                };
                *slot = Some(slot.map_or(until, |t| t.min(until)));
            }
            Availability::SignIn | Availability::NoPlan => {}
        }
    }
    PoolStatus {
        status: match (accounts.is_empty(), limited) {
            (true, _) => "empty",
            (_, Some(_)) => "limited",
            _ => "unavailable",
        },
        retry_at: limited.into_iter().chain(blocked).min(),
    }
}
