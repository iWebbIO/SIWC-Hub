//! Updates on the desktop: a newer signed release found through the endpoint
//! in tauri.conf.json (this project's own GitHub releases, over https),
//! downloaded, verified against the public key the app was built with, and
//! installed when the user says so. The console decides when to look
//! (`src/updates.ts`) and shows what was found.
//!
//! Adapted from RMA's updater (same shape, no delta patches and no daemon to
//! stop: SIWC Hub's proxy runs in this process, so installing replaces the
//! whole app in one step).
//!
//! The request is the updater plugin's own: the shell adds no header, no
//! query and no identifier of its own to it.
//!
//! Windows, macOS and Linux AppImages install in place. The installer is
//! fetched in the background as soon as a check finds it, and held in memory
//! until the user confirms, so installing is one click. Other Linux builds
//! (deb/rpm/pacman) are sent to the release page: a package manager owns
//! those installs.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::Value;
#[cfg(target_os = "linux")]
use tauri::Manager;
use tauri::{AppHandle, Emitter, Url};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::{Update, UpdaterExt};

/// What a look found, as the console shows it.
#[derive(Clone, Serialize)]
pub struct Check {
    /// False while the build carries no public key: releases are not signed
    /// for it yet, so nothing was asked of the network.
    pub enabled: bool,
    pub available: Option<Available>,
}

/// A newer release.
#[derive(Clone, Serialize)]
pub struct Available {
    pub version: String,
    pub notes: Option<String>,
    pub date: Option<String>,
    /// The release page the dialog opens, from the feed's `page` key.
    pub page: Option<String>,
    /// Whether this build installs the update itself or opens `page`.
    pub can_install: bool,
    /// Whether the installer for this version is already in memory, so an
    /// install starts without a wait.
    pub ready: bool,
}

/// Download progress, emitted as `update-progress` while an installer is
/// fetched (background staging included, so the dialog can show it).
#[derive(Clone, Serialize)]
struct Progress {
    downloaded: u64,
    total: Option<u64>,
    percent: Option<u8>,
}

/// The installer for one version, held in memory until an install takes it or
/// the app quits.
struct Staged {
    version: String,
    bytes: Vec<u8>,
}

/// One slot: a copy for a newer version replaces the one it finds.
static STAGED: Mutex<Option<Staged>> = Mutex::new(None);

/// Set while a background download runs, so a second check does not start
/// another one beside it.
static STAGING: AtomicBool = AtomicBool::new(false);

/// One install at a time. Two clicks would otherwise both start an installer
/// over the same files.
static INSTALLING: AtomicBool = AtomicBool::new(false);

/// The release page of the most recent check that got an answer. It is kept
/// here, not sent back as an argument, so the open command takes no URL and
/// can only open the page the feed announced.
static PAGE: Mutex<Option<String>> = Mutex::new(None);

/// Whether this build can update: the app carries the signing key's public
/// half. Until the key exists, the updater is never asked to look.
fn switched_on(app: &AppHandle) -> bool {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("pubkey"))
        .and_then(|k| k.as_str())
        .is_some_and(|k| !k.trim().is_empty())
}

fn can_install(app: &AppHandle) -> bool {
    #[cfg(target_os = "linux")]
    {
        // A package manager owns other installs. Tauri replaces the actual
        // AppImage, not the binary mounted inside it.
        appimage_install(app.env().appimage.is_some())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        true
    }
}

#[cfg(any(target_os = "linux", test))]
fn appimage_install(is_appimage: bool) -> bool {
    is_appimage
}

/// Looks for a newer release. Installable builds stage their update in the
/// background.
#[tauri::command]
pub async fn update_check(app: AppHandle) -> Result<Check, String> {
    if !switched_on(&app) {
        remember_page(None);
        return Ok(Check {
            enabled: false,
            available: None,
        });
    }
    let update = app.updater().map_err(|e| e.to_string())?.check().await;
    let update = match update {
        Ok(update) => update,
        // A release without a build for this platform (macOS, when CI had no
        // runner) has nothing to offer; it is not a failed check.
        Err(
            tauri_plugin_updater::Error::TargetNotFound(_)
            | tauri_plugin_updater::Error::TargetsNotFound(_),
        ) => None,
        Err(e) => return Err(format!("couldn't check for updates: {e}")),
    };
    let Some(update) = update else {
        remember_page(None);
        return Ok(Check {
            enabled: true,
            available: None,
        });
    };
    let page = page_from(&update.raw_json);
    remember_page(page.clone());
    let installable = can_install(&app);
    let version = update.version.clone();
    let available = Available {
        version: version.clone(),
        notes: update.body.clone(),
        date: update.date.map(|d| d.to_string()),
        page,
        can_install: installable,
        ready: installable && staged_for(&STAGED, &version),
    };
    // Fetched now, so the install is one click away. A failed fetch is dropped
    // without a word: the next check tries again, and an install fetches on
    // its own when no copy is held.
    if available.can_install && !available.ready {
        if let Some(flight) = InFlight::begin(&STAGING) {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                stage_with(flight, &STAGED, fetch(&app, &update)).await;
            });
        }
    }
    Ok(Check {
        enabled: true,
        available: Some(available),
    })
}

/// Download and verify the newer release, install it, and restart into the
/// new version. Link-only builds use `update_open_page`.
#[tauri::command]
pub async fn update_install(app: AppHandle) -> Result<(), String> {
    if !can_install(&app) {
        return Err("install from the release page".into());
    }
    if !switched_on(&app) {
        return Err("updates aren't switched on in this build".into());
    }
    let Some(_slot) = InstallSlot::take(&INSTALLING) else {
        return Err("an update is already being installed".into());
    };
    let Some(update) = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| format!("couldn't check for updates: {e}"))?
    else {
        return Err("this is already the newest version".into());
    };
    // Taken, not copied: a failed install must not leave the same package
    // behind for the next click to reuse. A retry fetches afresh. A copy for
    // another version is dropped here too, since it can never be right for
    // this update.
    //
    // The plugin verifies the signature of everything it downloads, and
    // checks the bytes again before the installer runs. A bad signature
    // leaves the running app alone.
    let staged = match take_staged(&STAGED, &update.version) {
        Some(staged) => staged,
        None => fetch(&app, &update).await?,
    };
    update
        .install(&staged.bytes)
        .map_err(|e| format!("the update didn't install: {e}"))?;
    // Linux AppImages and macOS replace the app in place and return here;
    // the Windows installer has already taken over and the process exited.
    app.restart();
}

/// Opens the release page of the most recent check. It takes no argument: the
/// page is the one the feed announced, so the console cannot send a link.
#[tauri::command]
pub fn update_open_page(app: AppHandle) -> Result<(), String> {
    let page = PAGE
        .lock()
        .expect("update page lock")
        .clone()
        .ok_or("no release page is known yet")?;
    app.opener()
        .open_url(&page, None::<&str>)
        .map_err(|e| e.to_string())
}

/// Keeps the page of a check that got an answer. A failed check returns
/// before this is called, so it leaves the page of the last good check.
fn remember_page(page: Option<String>) {
    *PAGE.lock().expect("update page lock") = page;
}

/// The release page from the feed's `page` key, or None when it is missing or
/// is not usable. The feed is not signed, so only an https address is kept:
/// the page is handed to the system's browser, and a file path or a script
/// link must never travel that way.
fn page_from(raw: &Value) -> Option<String> {
    let page = Url::parse(raw.get("page")?.as_str()?).ok()?;
    (page.scheme() == "https").then(|| page.to_string())
}

/// Downloads the release's installer, reporting progress to the console. The
/// plugin verifies its signature before returning the bytes.
async fn fetch(app: &AppHandle, update: &Update) -> Result<Staged, String> {
    let progress_app = app.clone();
    let bytes = update
        .download(
            move |downloaded, total| {
                let percent = total.and_then(|t| {
                    (t > 0).then(|| ((downloaded as u64).saturating_mul(100) / t).min(100) as u8)
                });
                let _ = progress_app.emit(
                    "update-progress",
                    Progress {
                        downloaded: downloaded as u64,
                        total,
                        percent,
                    },
                );
            },
            || {},
        )
        .await
        .map_err(|e| format!("the update didn't download: {e}"))?;
    Ok(Staged {
        version: update.version.clone(),
        bytes,
    })
}

/// Whether `slot` holds the installer for `version`.
fn staged_for(slot: &Mutex<Option<Staged>>, version: &str) -> bool {
    slot.lock()
        .expect("staged update lock")
        .as_ref()
        .is_some_and(|s| s.version == version)
}

/// Hands out the installer for `version`, and empties the slot whatever the
/// version is: the bytes leave the slot once, and only for the version asked.
fn take_staged(slot: &Mutex<Option<Staged>>, version: &str) -> Option<Staged> {
    let staged = slot.lock().expect("staged update lock").take()?;
    (staged.version == version).then_some(staged)
}

fn keep_staged(slot: &Mutex<Option<Staged>>, staged: Staged) {
    *slot.lock().expect("staged update lock") = Some(staged);
}

/// One background fetch. Its result is kept only when the fetch succeeds. The
/// flag is released when this returns, however it ended, so a failed fetch
/// never blocks the next check.
async fn stage_with<E>(
    _flight: InFlight<'_>,
    slot: &Mutex<Option<Staged>>,
    fetched: impl Future<Output = Result<Staged, E>>,
) {
    if let Ok(staged) = fetched.await {
        keep_staged(slot, staged);
    }
}

/// Holds the background fetch's flag until dropped. A fetch ends by itself
/// rather than by restarting the app, so the flag is given back however the
/// fetch ends.
struct InFlight<'a>(&'a AtomicBool);

impl<'a> InFlight<'a> {
    fn begin(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Holds the install slot until dropped. A landed install restarts the app,
/// so only a failed one ever gives the slot back.
struct InstallSlot<'a>(&'a AtomicBool);

impl<'a> InstallSlot<'a> {
    fn take(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for InstallSlot<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        appimage_install, keep_staged, page_from, stage_with, staged_for, take_staged, InFlight,
        InstallSlot, Staged,
    };
    use serde_json::json;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    fn staged(version: &str, bytes: Vec<u8>) -> Staged {
        Staged {
            version: version.into(),
            bytes,
        }
    }

    #[test]
    fn only_appimages_install_their_own_linux_updates() {
        assert!(appimage_install(true));
        assert!(!appimage_install(false));
    }

    #[test]
    fn a_second_install_is_refused_while_one_runs() {
        let flag = AtomicBool::new(false);
        let first = InstallSlot::take(&flag).expect("the first install takes the slot");
        assert!(
            InstallSlot::take(&flag).is_none(),
            "an overlapping install is refused"
        );
        drop(first);
        assert!(
            InstallSlot::take(&flag).is_some(),
            "a failed install gives the slot back"
        );
    }

    #[test]
    fn the_release_page_is_read_from_the_feed() {
        let feed = json!({
            "version": "0.2.0",
            "page": "https://github.com/iWebbIO/SIWC-Hub/releases/tag/v0.2.0"
        });
        assert_eq!(
            page_from(&feed).as_deref(),
            Some("https://github.com/iWebbIO/SIWC-Hub/releases/tag/v0.2.0")
        );
    }

    #[test]
    fn a_feed_without_a_usable_page_gives_none() {
        assert_eq!(
            page_from(&json!({ "version": "0.2.0" })),
            None,
            "no page key"
        );
        assert_eq!(page_from(&json!({ "page": 7 })), None, "not a string");
        assert_eq!(page_from(&json!({ "page": "" })), None, "an empty page");
        for page in [
            "http://example.com/release",
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
        ] {
            assert_eq!(
                page_from(&json!({ "page": page })),
                None,
                "{page} is not an https page"
            );
        }
    }

    #[test]
    fn a_staged_installer_is_handed_out_once_and_only_for_its_version() {
        let slot = Mutex::new(None);
        keep_staged(&slot, staged("0.2.0", vec![1, 2, 3]));
        assert!(staged_for(&slot, "0.2.0"));
        assert!(
            take_staged(&slot, "0.2.1").is_none(),
            "another version's installer is never handed out"
        );
        assert!(!staged_for(&slot, "0.2.0"), "the attempt empties the slot");

        keep_staged(&slot, staged("0.2.0", vec![1, 2, 3]));
        let taken = take_staged(&slot, "0.2.0").expect("the version asked for");
        assert_eq!(taken.bytes, vec![1, 2, 3]);
        assert!(
            take_staged(&slot, "0.2.0").is_none(),
            "the bytes are handed out once"
        );
    }

    #[test]
    fn a_second_background_fetch_is_refused_while_one_is_in_flight() {
        let flag = AtomicBool::new(false);
        let first = InFlight::begin(&flag).expect("the first fetch starts");
        assert!(
            InFlight::begin(&flag).is_none(),
            "a second check does not start another"
        );
        drop(first);
        assert!(
            InFlight::begin(&flag).is_some(),
            "a finished fetch frees the flag"
        );
    }

    #[test]
    fn a_failed_background_fetch_clears_the_flag_and_stages_nothing() {
        let flag = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let flight = InFlight::begin(&flag).expect("the fetch starts");
        tauri::async_runtime::block_on(stage_with(flight, &slot, async {
            Err::<Staged, &str>("the connection dropped")
        }));
        assert!(
            !staged_for(&slot, "0.2.0"),
            "nothing is kept from a failed fetch"
        );
        assert!(InFlight::begin(&flag).is_some(), "the next check may retry");
    }

    #[test]
    fn a_finished_background_fetch_keeps_its_bytes_and_frees_the_flag() {
        let flag = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let flight = InFlight::begin(&flag).expect("the fetch starts");
        tauri::async_runtime::block_on(stage_with(flight, &slot, async {
            Ok::<Staged, &str>(staged("0.2.0", vec![7, 7]))
        }));
        assert!(staged_for(&slot, "0.2.0"));
        assert!(InFlight::begin(&flag).is_some());
    }
}
