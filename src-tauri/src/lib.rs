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
async fn add_account(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<DashboardSnapshot, String> {
    let host_id = state.config.read().await.ext_agent_host_id.clone();
    let pending = start_auth_flow(AuthFlowRequest {
        host_id,
        existing: None,
        force_consent: false,
    })
    .await
    .map_err(|e| e.to_string())?;

    app.opener()
        .open_url(&pending.authorize_url, None::<&str>)
        .map_err(|e| format!("Failed to open system browser: {}", e))?;

    let profile = complete_auth_flow(&state.http, pending)
        .await
        .map_err(|e| e.to_string())?;

    state.upsert_account(profile).await?;
    Ok(state.snapshot().await)
}

#[tauri::command]
async fn reconnect_account(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    account_id: String,
    force_consent: bool,
) -> Result<DashboardSnapshot, String> {
    let host_id = state.config.read().await.ext_agent_host_id.clone();
    let existing = {
        let accounts = state.accounts.read().await;
        accounts
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
            .ok_or_else(|| "Account not found".to_string())?
    };

    let pending = start_auth_flow(AuthFlowRequest {
        host_id,
        existing: Some(existing),
        force_consent,
    })
    .await
    .map_err(|e| e.to_string())?;

    app.opener()
        .open_url(&pending.authorize_url, None::<&str>)
        .map_err(|e| format!("Failed to open system browser: {}", e))?;

    let profile = complete_auth_flow(&state.http, pending)
        .await
        .map_err(|e| e.to_string())?;

    state.upsert_account(profile).await?;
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

    revoke_account(&state.http, &removed).await;

    let mut cfg = state.config.write().await;
    if cfg.active_account_id.as_deref() == Some(account_id.as_str()) {
        cfg.active_account_id = state
            .accounts
            .read()
            .await
            .first()
            .map(|a| a.id.clone());
        state.store.save_config(&cfg).map_err(|e| e.to_string())?;
    }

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
) -> Result<DashboardSnapshot, String> {
    let mut cfg = state.config.write().await;
    cfg.routing_strategy = strategy;
    cfg.auto_failover = auto_failover;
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
            add_account,
            reconnect_account,
            sign_out_account,
            set_active_account,
            refresh_account_models,
            update_routing,
            regenerate_proxy_key,
            open_usage_settings,
            updates::update_check,
            updates::update_install,
            updates::update_open_page,
        ])
        .run(tauri::generate_context!())
        .expect("error while running SIWC Hub");
}
