use crate::models::{
    AccountProfile, AccountUsageSummary, AppConfig, RoutingStrategy, UsageEvent, WindowUsage,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct Store {
    base_dir: PathBuf,
}

impl Store {
    #[cfg(test)]
    pub(crate) fn isolated(base_dir: PathBuf) -> Self {
        fs::create_dir_all(&base_dir).unwrap();
        Self { base_dir }
    }

    pub fn open_default() -> Result<Self, StorageError> {
        let base_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("siwc-hub");
        fs::create_dir_all(&base_dir)?;
        set_dir_permissions(&base_dir);
        Ok(Self { base_dir })
    }

    fn config_path(&self) -> PathBuf {
        self.base_dir.join("config.json")
    }

    fn accounts_path(&self) -> PathBuf {
        self.base_dir.join("accounts.json")
    }

    fn usage_path(&self) -> PathBuf {
        self.base_dir.join("usage.jsonl")
    }

    pub fn load_or_init_config(&self) -> Result<AppConfig, StorageError> {
        let path = self.config_path();
        if path.exists() {
            let raw = fs::read_to_string(&path)?;
            if let Ok(cfg) = serde_json::from_str::<AppConfig>(&raw) {
                return Ok(cfg);
            }
        }

        // Generate one stable ext_agent_host_id per installation and a local proxy key.
        let mut key_bytes = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut key_bytes);
        let cfg = AppConfig {
            cache_affinity: false,
            oauth_name: crate::models::default_oauth_name(),
            account_labels: HashMap::new(),
            ext_agent_host_id: format!("urn:uuid:{}", Uuid::new_v4()),
            proxy_port: 8787,
            proxy_api_key: format!("siwc-local-{}", URL_SAFE_NO_PAD.encode(key_bytes)),
            routing_strategy: RoutingStrategy::RoundRobin,
            auto_failover: true,
            active_account_id: None,
        };
        self.save_config(&cfg)?;
        Ok(cfg)
    }

    pub fn save_config(&self, cfg: &AppConfig) -> Result<(), StorageError> {
        let bytes = serde_json::to_vec_pretty(cfg)?;
        atomic_write_private(&self.config_path(), &bytes)
    }

    pub fn load_accounts(&self) -> Result<Vec<AccountProfile>, StorageError> {
        let path = self.accounts_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save_accounts(&self, accounts: &[AccountProfile]) -> Result<(), StorageError> {
        let bytes = serde_json::to_vec_pretty(accounts)?;
        atomic_write_private(&self.accounts_path(), &bytes)
    }

    pub fn append_usage(&self, event: &UsageEvent) -> Result<(), StorageError> {
        let path = self.usage_path();
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        set_file_permissions(&path);
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        file.write_all(&line)?;
        Ok(())
    }

    pub fn clear_usage_journal(&self) -> Result<(), StorageError> {
        let path = self.usage_path();
        {
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)?;
            set_file_permissions(&path);
            file.sync_all()?;
        }
        Ok(())
    }

    pub fn load_usage(&self) -> Result<UsageLedger, StorageError> {
        let mut ledger = UsageLedger::default();
        let path = self.usage_path();
        if !path.exists() {
            return Ok(ledger);
        }
        let file = fs::File::open(path)?;
        let reader = BufReader::new(file);
        let now = Utc::now();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<UsageEvent>(&line) else {
                continue;
            };
            ledger.record(ev, now);
        }
        Ok(ledger)
    }
}

/// Replay once at startup, then expire only the counters crossing a window boundary.
#[derive(Default)]
pub struct UsageLedger {
    totals: HashMap<String, AccountUsageSummary>,
    recent: BTreeMap<(DateTime<Utc>, String), WindowUsage>,
    last_check: Option<DateTime<Utc>>,
}

impl UsageLedger {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn record(&mut self, ev: UsageEvent, now: DateTime<Utc>) {
        self.summaries(now);
        let read = ev.cache_read_reported.unwrap_or(ev.cached_tokens > 0)
            && ev.cached_tokens <= ev.input_tokens;
        let cached = if read { ev.cached_tokens } else { 0 };
        let written = ev
            .cache_write_tokens
            .filter(|n| *n <= ev.input_tokens - cached);
        let counts = WindowUsage {
            requests: 1,
            input_tokens: ev.input_tokens,
            output_tokens: ev.output_tokens,
            cached_tokens: cached,
            cache_read_input_tokens: if read { ev.input_tokens } else { 0 },
            cache_write_tokens: written.unwrap_or(0),
            cache_write_input_tokens: if written.is_some() {
                ev.input_tokens
            } else {
                0
            },
            missing_usage: u64::from(ev.total_tokens == 0 && ev.status_code < 400),
            reasoning_tokens: ev.reasoning_tokens,
            total_tokens: ev.total_tokens,
            rate_limit_hits: u64::from(
                ev.status_code == 429
                    || ev.error_code.as_deref()
                        == Some("subscription_sharing_usage_limit_exceeded"),
            ),
            errors: u64::from(ev.status_code >= 400 || ev.error_code.is_some()),
        };
        let entry = self.totals.entry(ev.account_id.clone()).or_default();
        entry.all_time.merge(&counts, u64::saturating_add);
        if ev.timestamp >= now - Duration::hours(5) {
            entry.window_5h.merge(&counts, u64::saturating_add);
        }
        if ev.timestamp >= now - Duration::days(7) {
            entry.window_7d.merge(&counts, u64::saturating_add);
            self.recent
                .entry((ev.timestamp, ev.account_id))
                .or_default()
                .merge(&counts, u64::saturating_add);
        }
        if ev.total_tokens > 0 {
            let total = entry.by_model.entry(ev.model).or_default();
            *total = total.saturating_add(ev.total_tokens);
        }
        entry.last_request_at = entry.last_request_at.max(Some(ev.timestamp));
    }

    pub fn summaries(&mut self, now: DateTime<Utc>) -> &HashMap<String, AccountUsageSummary> {
        let last = self.last_check.unwrap_or(now);
        if now > last {
            let window = Duration::hours(5);
            for ((_, id), counts) in self
                .recent
                .range((last - window, String::new())..(now - window, String::new()))
            {
                if let Some(entry) = self.totals.get_mut(id) {
                    entry.window_5h.merge(counts, u64::saturating_sub);
                }
            }
            let cutoff = now - Duration::days(7);
            while self
                .recent
                .first_key_value()
                .is_some_and(|((t, _), _)| *t < cutoff)
            {
                if let Some(((_, id), counts)) = self.recent.pop_first() {
                    if let Some(entry) = self.totals.get_mut(&id) {
                        entry.window_7d.merge(&counts, u64::saturating_sub);
                    }
                }
            }
        }
        self.last_check = Some(last.max(now));
        &self.totals
    }
}

fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        set_file_permissions(&tmp);
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    set_file_permissions(path);
    Ok(())
}

#[cfg(unix)]
fn set_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_file_permissions(_path: &Path) {}

#[cfg(unix)]
fn set_dir_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_dir_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_journal_handles_legacy_missing_and_real_zero_and_rolls_over() {
        let now = Utc::now();
        let mut ledger = UsageLedger::default();
        let mut row = serde_json::json!({
            "timestamp":now,"model":"model","account_id":"a","endpoint":"/v1/responses",
            "input_tokens":1000,"output_tokens":25,"total_tokens":1025,
            "cached_tokens":0,"reasoning_tokens":0,"status_code":200
        });
        for read in [0, 900] {
            row["cached_tokens"] = read.into();
            ledger.record(serde_json::from_value(row.clone()).unwrap(), now);
        }
        row["cached_tokens"] = 0.into();
        row["cache_read_reported"] = true.into();
        row["cache_write_tokens"] = 400.into();
        ledger.record(serde_json::from_value(row).unwrap(), now);
        let w = &ledger.summaries(now)["a"].window_5h;
        assert_eq!(w.input_tokens, 3000);
        assert_eq!(w.cached_tokens, 900);
        assert_eq!(w.cache_read_input_tokens, 2000);
        assert_eq!(w.cache_write_tokens, 400);
        assert_eq!(w.cache_write_input_tokens, 1000);
        assert_eq!(
            ledger.summaries(now + Duration::hours(6))["a"]
                .window_5h
                .cached_tokens,
            0
        );
        assert_eq!(
            ledger.summaries(now + Duration::hours(6))["a"]
                .window_7d
                .cached_tokens,
            900
        );
        assert_eq!(
            ledger.summaries(now + Duration::days(8))["a"]
                .window_7d
                .cache_write_tokens,
            0
        );
        assert_eq!(
            ledger.summaries(now + Duration::days(8))["a"]
                .all_time
                .cache_write_tokens,
            400
        );
    }

    #[test]
    fn legacy_settings_keep_their_identity_and_default_oauth_name() {
        let cfg: AppConfig = serde_json::from_value(serde_json::json!({
            "ext_agent_host_id": "old-host", "proxy_port": 8787, "proxy_api_key": "old-key",
            "routing_strategy": "pinned", "auto_failover": false, "active_account_id": "a"
        }))
        .unwrap();
        let saved = serde_json::to_value(cfg).unwrap();
        assert_eq!(saved["oauth_name"], "SIWC Hub");
        assert_eq!(saved["proxy_api_key"], "old-key");
        assert_eq!(saved["ext_agent_host_id"], "old-host");
        assert_eq!(saved["active_account_id"], "a");
    }
}
