use crate::models::{
    AccountProfile, AccountUsageSummary, AppConfig, RoutingStrategy, UsageEvent, WindowUsage,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde::de::IgnoredAny;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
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

    /// The data directory: `SIWC_HUB_DATA_DIR` for an isolated run, otherwise
    /// the per-user configuration folder.
    pub fn default_dir() -> PathBuf {
        std::env::var_os("SIWC_HUB_DATA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::config_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("siwc-hub")
            })
    }

    pub fn open_default() -> Result<Self, StorageError> {
        let base_dir = Self::default_dir();
        fs::create_dir_all(&base_dir)?;
        set_dir_permissions(&base_dir);
        let store = Self { base_dir };
        Ok(store)
    }

    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.base_dir
    }

    /// Two processes rotating the same refresh tokens would disconnect every
    /// account, so only one may own this directory. Held until exit; this also
    /// covers the stable and nightly builds, which share it.
    pub fn lock(&self) -> std::io::Result<fs::File> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.base_dir.join("instance.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "another SIWC Hub is already using these accounts",
            )),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Interrupted writes leave copies of the tokens behind. Call only while
    /// holding the lock.
    pub fn remove_stale_temp_files(&self) {
        let Ok(entries) = fs::read_dir(&self.base_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().contains(".tmp.") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Read a JSON file. A damaged one is set aside, never overwritten, and the
    /// previous good copy is used. `None` means there was never a file.
    fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &Path,
    ) -> Result<Option<T>, StorageError> {
        let backup = path.with_extension("bak");
        let parse =
            |p: &Path| -> Result<T, StorageError> { Ok(serde_json::from_slice(&fs::read(p)?)?) };
        if !path.exists() {
            return if backup.exists() {
                parse(&backup).map(Some)
            } else {
                Ok(None)
            };
        }
        match parse(path) {
            Ok(value) => Ok(Some(value)),
            Err(StorageError::Json(error)) => {
                let aside = path.with_extension(format!("corrupt.{}", Uuid::new_v4()));
                fs::rename(path, &aside)?;
                tracing::error!(
                    "{} was unreadable ({error}); kept as {}",
                    path.display(),
                    aside.display()
                );
                match parse(&backup) {
                    Ok(value) => Ok(Some(value)),
                    Err(_) => Ok(None),
                }
            }
            Err(error) => Err(error),
        }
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
        if let Some(cfg) = self.read_json::<AppConfig>(&self.config_path())? {
            return Ok(cfg);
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
            run_in_background: true,
        };
        self.save_config(&cfg)?;
        Ok(cfg)
    }

    pub fn save_config(&self, cfg: &AppConfig) -> Result<(), StorageError> {
        let bytes = serde_json::to_vec_pretty(cfg)?;
        atomic_write_private(&self.config_path(), &bytes)
    }

    pub fn load_accounts(&self) -> Result<Vec<AccountProfile>, StorageError> {
        Ok(self.read_json(&self.accounts_path())?.unwrap_or_default())
    }

    pub fn save_accounts(&self, accounts: &[AccountProfile]) -> Result<(), StorageError> {
        let bytes = serde_json::to_vec_pretty(accounts)?;
        atomic_write_private(&self.accounts_path(), &bytes)
    }

    pub fn discard_account_backup(&self) {
        let _ = fs::remove_file(self.accounts_path().with_extension("bak"));
    }

    pub fn append_usage(&self, event: &UsageEvent) -> Result<(), StorageError> {
        let path = self.usage_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;
        set_file_permissions(&path);
        let mut line = Vec::new();
        // A write cut short by a crash must not swallow the next event too.
        if file.seek(SeekFrom::End(0))? > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0u8];
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                line.push(b'\n');
            }
        }
        line.append(&mut serde_json::to_vec(event)?);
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
        for line in reader.split(b'\n') {
            // Damaged lines, blank or binary, cost only themselves.
            let Ok(ev) = serde_json::from_slice::<UsageEvent>(&line?) else {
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
    let written = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        set_file_permissions(&tmp);
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        // Keep the last good copy for recovery from a damaged file.
        if fs::read(path).is_ok_and(|old| serde_json::from_slice::<IgnoredAny>(&old).is_ok()) {
            fs::copy(path, path.with_extension("bak"))?;
        }
        replace(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    set_file_permissions(path);
    Ok(())
}

/// Windows refuses to replace a file that a scanner or indexer has open for a
/// moment, so try again briefly before reporting failure.
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut wait = 10;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if wait > 320 => return Err(e),
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(wait));
                wait *= 2;
            }
        }
    }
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

    fn temp() -> Store {
        Store::isolated(std::env::temp_dir().join(format!("siwc-store-{}", Uuid::new_v4())))
    }

    #[test]
    fn a_damaged_file_is_set_aside_and_the_last_good_copy_used() {
        let store = temp();
        let mut cfg = store.load_or_init_config().unwrap();
        let key = cfg.proxy_api_key.clone();
        cfg.proxy_port = 9000;
        store.save_config(&cfg).unwrap();
        fs::write(store.config_path(), b"{ torn").unwrap();
        assert_eq!(store.load_or_init_config().unwrap().proxy_api_key, key);
        let kept = fs::read_dir(store.dir())
            .unwrap()
            .flatten()
            .any(|f| f.file_name().to_string_lossy().contains("corrupt"));
        assert!(kept);
        fs::write(store.accounts_path(), b"nonsense").unwrap();
        assert!(store.load_accounts().unwrap().is_empty());
        let _ = fs::remove_dir_all(store.dir());
    }

    #[test]
    fn one_owner_per_directory_and_leftovers_are_cleared() {
        let store = temp();
        let held = store.lock().unwrap();
        assert!(store.lock().is_err());
        drop(held);
        assert!(store.lock().is_ok());
        let leftover = store.dir().join("accounts.tmp.abc");
        fs::write(&leftover, b"secret").unwrap();
        store.remove_stale_temp_files();
        assert!(!leftover.exists());
        let _ = fs::remove_dir_all(store.dir());
    }

    #[test]
    fn a_torn_journal_line_loses_only_itself() {
        let store = temp();
        let event: UsageEvent = serde_json::from_value(serde_json::json!({
            "timestamp":Utc::now(),"model":"m","account_id":"a","endpoint":"e","input_tokens":1,
            "output_tokens":1,"total_tokens":2,"cached_tokens":0,"reasoning_tokens":0,"status_code":200
        }))
        .unwrap();
        store.append_usage(&event).unwrap();
        let mut file = OpenOptions::new()
            .append(true)
            .open(store.usage_path())
            .unwrap();
        file.write_all(b"{\"torn\xff").unwrap();
        store.append_usage(&event).unwrap();
        let mut ledger = store.load_usage().unwrap();
        assert_eq!(ledger.summaries(Utc::now())["a"].all_time.requests, 2);
        let _ = fs::remove_dir_all(store.dir());
    }
}
