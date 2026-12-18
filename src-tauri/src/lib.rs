mod models;
mod proxy;
mod siwc;
mod state;
mod storage;
mod updates;

use crate::models::{DashboardSnapshot, RoutingStrategy, CHATGPT_USAGE_SETTINGS_URL};
use crate::siwc::{complete_auth_flow, revoke_account, start_auth_flow, AuthFlowRequest};
use crate::state::AppState;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use std::sync::Arc;
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

#[tauri::command]
async fn get_dashboard(state: State<'_, Arc<AppState>>) -> Result<DashboardSnapshot, String> {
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
    let removed = {
        let mut accounts = state.accounts.write().await;
        let idx = accounts
            .iter()
            .position(|a| a.id == account_id)
            .ok_or_else(|| "Account not found".to_string())?;
        let acc = accounts.remove(idx);
        state
            .store
            .save_accounts(&accounts)
            .map_err(|e| e.to_string())?;
        acc
    };

    let mut cfg = state.config.write().await;
    cfg.account_labels.remove(&account_id);
    if cfg.active_account_id.as_deref() == Some(account_id.as_str()) {
        cfg.active_account_id = state.accounts.read().await.first().map(|a| a.id.clone());
    }
    let saved = state.store.save_config(&cfg);
    drop(cfg);
    revoke_account(&state.http, &removed).await;
    saved.map_err(|e| e.to_string())?;
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn set_active_account(
    state: State<'_, Arc<AppState>>,
    account_id: String,
) -> Result<DashboardSnapshot, String> {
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

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter("siwc_hub=info")
        .init();

    let app_state = AppState::init().expect("failed to initialize SIWC Hub state");
    let proxy_state = app_state.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(app_state)
        .setup(move |_app| {
            tauri::async_runtime::spawn(async move {
                proxy::start_proxy_server(proxy_state).await;
            });
            Ok(())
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
            updates::update_check,
            updates::update_install,
            updates::update_open_page,
        ])
        .run(tauri::generate_context!())
        .expect("error while running SIWC Hub");
}
