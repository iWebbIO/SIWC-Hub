use crate::models::{
    AccountProfile, AccountUsageSummary, AppConfig, RoutingStrategy, UsageEvent, WindowUsage,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{Duration, Utc};
use rand::RngCore;
use std::collections::HashMap;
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
        let line = serde_json::to_string(event)?;
        writeln!(file, "{}", line)?;
        Ok(())
    }

    pub fn load_usage_summaries(
        &self,
    ) -> Result<HashMap<String, AccountUsageSummary>, StorageError> {
        let path = self.usage_path();
        if !path.exists() {
            return Ok(HashMap::new());
        }
        let file = fs::File::open(path)?;
        let reader = BufReader::new(file);
        let now = Utc::now();
        let cutoff_5h = now - Duration::hours(5);
        let cutoff_7d = now - Duration::days(7);

        let mut map: HashMap<String, AccountUsageSummary> = HashMap::new();
        for line in reader.lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<UsageEvent>(&line) else {
                continue;
            };
            let entry = map.entry(ev.account_id.clone()).or_default();
            apply_event(&mut entry.all_time, &ev);
            if ev.timestamp >= cutoff_7d {
                apply_event(&mut entry.window_7d, &ev);
            }
            if ev.timestamp >= cutoff_5h {
                apply_event(&mut entry.window_5h, &ev);
            }
            if ev.total_tokens > 0 {
                *entry.by_model.entry(ev.model.clone()).or_insert(0) += ev.total_tokens;
            }
            entry.last_request_at = Some(match entry.last_request_at {
                Some(prev) if prev > ev.timestamp => prev,
                _ => ev.timestamp,
            });
        }
        Ok(map)
    }
}

fn apply_event(w: &mut WindowUsage, ev: &UsageEvent) {
    w.requests += 1;
    w.input_tokens += ev.input_tokens;
    w.output_tokens += ev.output_tokens;
    w.cached_tokens += ev.cached_tokens;
    w.reasoning_tokens += ev.reasoning_tokens;
    w.total_tokens += ev.total_tokens;
    if ev.status_code == 429
        || ev.error_code.as_deref() == Some("subscription_sharing_usage_limit_exceeded")
    {
        w.rate_limit_hits += 1;
    }
    if ev.status_code >= 400 || ev.error_code.is_some() {
        w.errors += 1;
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
