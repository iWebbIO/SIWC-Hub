mod models;
mod proxy;
mod siwc;
mod state;
mod storage;
mod updates;

use crate::models::{DashboardSnapshot, RoutingStrategy, CHATGPT_USAGE_SETTINGS_URL};
use crate::siwc::{complete_auth_flow, start_auth_flow, AuthFlowRequest};
use crate::state::AppState;
use crate::storage::Store;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use std::sync::Arc;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_opener::OpenerExt;

/// Why the app could not start, shown in the window instead of dying silently.
struct StartupError(String);

#[tauri::command]
async fn get_dashboard(app: AppHandle) -> Result<DashboardSnapshot, String> {
    if let Some(error) = app.try_state::<StartupError>() {
        return Err(error.0.clone());
    }
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or("SIWC Hub is still starting.")?;
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn sign_in(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    request_id: String,
    account_id: Option<String>,
    force_consent: bool,
) -> Result<DashboardSnapshot, String> {
    let profile = state
        .sign_ins
        .run(request_id, async {
            let cfg = state.config.read().await.clone();
            let existing = match account_id {
                Some(id) => Some(
                    state
                        .accounts
                        .read()
                        .await
                        .iter()
                        .find(|a| a.id == id)
                        .cloned()
                        .ok_or("Account not found")?,
                ),
                None => None,
            };
            let pending = start_auth_flow(AuthFlowRequest {
                host_id: cfg.ext_agent_host_id,
                oauth_name: cfg.oauth_name,
                existing,
                force_consent,
            })
            .await
            .map_err(|e| e.to_string())?;
            app.opener()
                .open_url(&pending.authorize_url, None::<&str>)
                .map_err(|e| format!("Failed to open system browser: {}", e))?;
            complete_auth_flow(&state.http, pending)
                .await
                .map_err(|e| e.to_string())
        })
        .await?;
    if let Some(profile) = profile {
        state.upsert_account(profile).await?;
    }
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn cancel_sign_in(
    state: State<'_, Arc<AppState>>,
    request_id: String,
) -> Result<bool, String> {
    Ok(state.sign_ins.cancel(&request_id).await)
}

fn clean_name(value: &str) -> Result<String, String> {
    let name = value.trim();
    if name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("Use a single line of up to 64 characters.".into());
    }
    Ok(name.to_owned())
}

#[tauri::command]
async fn set_oauth_name(
    state: State<'_, Arc<AppState>>,
    name: String,
) -> Result<DashboardSnapshot, String> {
    let name = clean_name(&name)?;
    if name.is_empty() {
        return Err("Enter an OAuth name.".into());
    }
    let mut cfg = state.config.write().await;
    let mut next = cfg.clone();
    next.oauth_name = name;
    state.store.save_config(&next).map_err(|e| e.to_string())?;
    *cfg = next;
    drop(cfg);
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn rename_account(
    state: State<'_, Arc<AppState>>,
    account_id: String,
    name: String,
) -> Result<DashboardSnapshot, String> {
    let label = clean_name(&name)?;
    let mut cfg = state.config.write().await;
    if !state
        .accounts
        .read()
        .await
        .iter()
        .any(|a| a.id == account_id)
    {
        return Err("Account not found".into());
    }
    let mut next = cfg.clone();
    if label.is_empty() {
        next.account_labels.remove(&account_id);
    } else {
        next.account_labels.insert(account_id, label);
    }
    state.store.save_config(&next).map_err(|e| e.to_string())?;
    *cfg = next;
    drop(cfg);
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn sign_out_account(
    state: State<'_, Arc<AppState>>,
    account_id: String,
) -> Result<DashboardSnapshot, String> {
    state.sign_out(&account_id).await?;
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn set_proxy_port(
    state: State<'_, Arc<AppState>>,
    port: u16,
) -> Result<DashboardSnapshot, String> {
    if port < 1024 {
        return Err("Choose a port from 1024 to 65535.".into());
    }
    let mut cfg = state.config.write().await;
    let mut next = cfg.clone();
    next.proxy_port = port;
    state.store.save_config(&next).map_err(|e| e.to_string())?;
    let changed = cfg.proxy_port != port;
    *cfg = next;
    drop(cfg);
    if changed {
        state.port_changed.notify_one();
        // Give the listener a moment so the snapshot reports the new one.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn set_run_in_background(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<DashboardSnapshot, String> {
    let mut cfg = state.config.write().await;
    let mut next = cfg.clone();
    next.run_in_background = enabled;
    state.store.save_config(&next).map_err(|e| e.to_string())?;
    *cfg = next;
    drop(cfg);
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn dismiss_notice(state: State<'_, Arc<AppState>>) -> Result<DashboardSnapshot, String> {
    *state.notice.lock().unwrap() = None;
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn open_logs(app: AppHandle) -> Result<(), String> {
    let dir = log_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    app.opener()
        .open_path(dir.to_string_lossy(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_active_account(
    state: State<'_, Arc<AppState>>,
    account_id: String,
) -> Result<DashboardSnapshot, String> {
    if !state
        .accounts
        .read()
        .await
        .iter()
        .any(|a| a.id == account_id)
    {
        return Err("Account not found".into());
    }
    let mut cfg = state.config.write().await;
    cfg.active_account_id = Some(account_id);
    state.store.save_config(&cfg).map_err(|e| e.to_string())?;
    drop(cfg);
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn refresh_account_models(
    state: State<'_, Arc<AppState>>,
    account_id: String,
) -> Result<DashboardSnapshot, String> {
    state.refresh_models_for(&account_id).await?;
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn update_routing(
    state: State<'_, Arc<AppState>>,
    strategy: RoutingStrategy,
    auto_failover: bool,
    cache_affinity: Option<bool>,
) -> Result<DashboardSnapshot, String> {
    let mut cfg = state.config.write().await;
    cfg.routing_strategy = strategy;
    cfg.auto_failover = auto_failover;
    if let Some(enabled) = cache_affinity {
        cfg.cache_affinity = enabled;
    }
    state.store.save_config(&cfg).map_err(|e| e.to_string())?;
    drop(cfg);
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn regenerate_proxy_key(
    state: State<'_, Arc<AppState>>,
) -> Result<DashboardSnapshot, String> {
    let mut key_bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut key_bytes);
    let mut cfg = state.config.write().await;
    cfg.proxy_api_key = format!("siwc-local-{}", URL_SAFE_NO_PAD.encode(key_bytes));
    state.store.save_config(&cfg).map_err(|e| e.to_string())?;
    drop(cfg);
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn clear_usage_metrics(state: State<'_, Arc<AppState>>) -> Result<DashboardSnapshot, String> {
    state.clear_usage_metrics().await?;
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn open_usage_settings(app: AppHandle) -> Result<(), String> {
    app.opener()
        .open_url(CHATGPT_USAGE_SETTINGS_URL, None::<&str>)
        .map_err(|e| e.to_string())
}

fn log_dir() -> std::path::PathBuf {
    Store::default_dir().join("logs")
}

/// A windowed release build has no console, so keep a week of log files.
fn start_logging() {
    let file = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("siwc-hub")
        .filename_suffix("log")
        .max_log_files(7)
        .build(log_dir());
    let builder = tracing_subscriber::fmt().with_env_filter("siwc_hub_lib=info,siwc_hub=info");
    match file {
        Ok(file) => builder.with_ansi(false).with_writer(file).init(),
        Err(e) => {
            builder.init();
            tracing::warn!("Logging to the console only: {e}");
        }
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("{info}");
        default_hook(info);
    }));
}

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Set once the tray icon exists; without it a hidden window could not return.
struct HasTray;

fn create_tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open SIWC Hub", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("SIWC Hub")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    app.manage(HasTray);
    Ok(())
}

fn start(app: &tauri::App) {
    match AppState::init() {
        Ok(state) => {
            app.manage(state.clone());
            tauri::async_runtime::spawn(proxy::start_proxy_server(state.clone()));
            tauri::async_runtime::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(30));
                loop {
                    tick.tick().await;
                    state.maintain().await;
                }
            });
        }
        Err(e) => {
            tracing::error!("SIWC Hub could not start: {e}");
            app.manage(StartupError(format!("SIWC Hub could not start: {e}")));
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    start_logging();

    tauri::Builder::default()
        // First, so a second launch only brings the running window forward.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_window(app)
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            start(app);
            if let Err(e) = create_tray(app) {
                tracing::warn!("No tray icon: {e}");
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            let WindowEvent::CloseRequested { api, .. } = event else {
                return;
            };
            let app = window.app_handle();
            let keep = app.try_state::<HasTray>().is_some()
                && app.try_state::<Arc<AppState>>().is_some_and(|state| {
                    state
                        .config
                        .try_read()
                        .map_or(true, |cfg| cfg.run_in_background)
                });
            if keep {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_dashboard,
            sign_in,
            cancel_sign_in,
            set_oauth_name,
            rename_account,
            sign_out_account,
            set_active_account,
            refresh_account_models,
            update_routing,
            regenerate_proxy_key,
            clear_usage_metrics,
            open_usage_settings,
            set_proxy_port,
            set_run_in_background,
            dismiss_notice,
            open_logs,
            updates::update_check,
            updates::update_install,
            updates::update_open_page,
        ])
        .build(tauri::generate_context!())
        .expect("error while building SIWC Hub")
        .run(|_app, _event| {
            #[cfg(target_os = "macos")]
            if let RunEvent::Reopen { .. } = _event {
                show_window(_app);
            }
            #[cfg(not(target_os = "macos"))]
            let _: RunEvent;
        });
}
