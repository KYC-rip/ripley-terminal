//! Tauri commands backing the renderer's `platform.agent` bridge: read status, patch
//! config (which reconciles the running server), and rotate the access key.

use serde_json::json;
use tauri::{AppHandle, Manager};

use crate::agent::{gateway, AgentGatewayState};
use crate::wallet::WalletState;

pub(crate) fn mask_key(k: &str) -> String {
    let char_count = k.chars().count();
    if char_count <= 4 {
        return "RG-…".to_string();
    }
    let tail: String = k.chars().skip(char_count.saturating_sub(4)).collect();
    format!("RG-…{tail}")
}

pub(crate) fn validate_gateway_port(raw: &serde_json::Value) -> Result<u16, String> {
    let v = raw
        .as_u64()
        .ok_or_else(|| "Invalid port: must be an integer in 1024..=65535".to_string())?;
    let port = u16::try_from(v)
        .map_err(|_| format!("Invalid port {v}: must be in 1024..=65535"))?;
    if !(1024..=65535).contains(&port) {
        return Err(format!(
            "Invalid port {port}: must be an unprivileged port in 1024..=65535"
        ));
    }
    Ok(port)
}

async fn status_json(app: &AppHandle) -> serde_json::Value {
    let gw = app.state::<AgentGatewayState>();
    let cfg = gw.config().await;
    let running = gw.is_running().await;
    let wallet = app.state::<WalletState>();
    let address = wallet.get_primary_address().await;
    // The wallet the gateway serves (the resident one), by id and display name, so the UI can
    // say WHICH wallet's account #n it is spending from.
    let wallet_id = wallet.get_active_identity_id().await;
    let wallet_name = wallet_id.as_ref().and_then(|id| {
        crate::commands::identity::load_identities(app).into_iter().find(|i| &i.id == id).map(|i| i.name)
    });
    json!({
        "enabled": cfg.enabled,
        "running": running,
        "port": cfg.port,
        "apiKeyMasked": mask_key(&cfg.api_key),
        "boundGrantId": cfg.bound_grant_id,
        "accountIndex": cfg.account_index,
        "address": address,
        "walletId": wallet_id,
        "walletName": wallet_name,
    })
}

#[tauri::command]
pub async fn agent_gateway_status(app: AppHandle) -> Result<serde_json::Value, String> {
    Ok(status_json(&app).await)
}

/// Patch the gateway config, persist it, and reconcile the running server. `patch` is a
/// partial object — only the keys present are applied. Returns the fresh status.
#[tauri::command]
pub async fn agent_gateway_set_config(
    app: AppHandle,
    patch: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let gw = app.state::<AgentGatewayState>();
    let mut cfg = gw.config().await;
    let old_port = cfg.port;

    if let Some(v) = patch.get("enabled").and_then(|v| v.as_bool()) {
        cfg.enabled = v;
    }
    if let Some(raw_port) = patch.get("port") {
        if !raw_port.is_null() {
            cfg.port = validate_gateway_port(raw_port)?;
        }
    }
    // boundGrantId is nullable: an explicit null clears it (back to read-only).
    if patch.get("boundGrantId").is_some() {
        cfg.bound_grant_id = patch.get("boundGrantId").and_then(|v| {
            if v.is_null() {
                None
            } else {
                v.as_str().map(String::from)
            }
        });
    }
    if let Some(v) = patch.get("accountIndex").and_then(|v| v.as_u64()) {
        cfg.account_index = v as u32;
    }

    gw.set_config(cfg.clone()).await;
    gateway::persist_config(&app, &cfg)?;

    // Reconcile the listener. boundGrantId / accountIndex are read live per-request, so
    // only enable/port changes need to touch the server.
    let running = gw.is_running().await;
    let port_changed = old_port != cfg.port;
    if cfg.enabled && (!running || port_changed) {
        if running && port_changed {
            gateway::stop(&app).await;
        }
        gateway::start(app.clone()).await?;
    } else if !cfg.enabled && running {
        gateway::stop(&app).await;
    }

    Ok(status_json(&app).await)
}

/// Mint a new access key (severs agents holding the old one). Returns the full key ONCE.
#[tauri::command]
pub async fn agent_gateway_rotate_key(app: AppHandle) -> Result<serde_json::Value, String> {
    let gw = app.state::<AgentGatewayState>();
    let mut cfg = gw.config().await;
    cfg.api_key = gateway::gen_key();
    gw.set_config(cfg.clone()).await;
    gateway::persist_config(&app, &cfg)?;
    Ok(json!({ "apiKey": cfg.api_key }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_key_is_utf8_char_safe() {
        assert_eq!(mask_key(""), "RG-…");
        assert_eq!(mask_key("abcd"), "RG-…");
        assert_eq!(mask_key("🔑🔑🔑🔑"), "RG-…");
        assert_eq!(mask_key("RG-0123456789ABCDEF"), "RG-…CDEF");
        // Multi-byte UTF-8 characters near the end must never panic on byte boundaries.
        assert_eq!(mask_key("RG-αβγδε"), "RG-…βγδε");
        assert_eq!(mask_key("key-with-emoji-🔑🔒"), "RG-…i-🔑🔒");
    }

    #[test]
    fn validate_gateway_port_enforces_unprivileged_u16_range() {
        assert_eq!(validate_gateway_port(&json!(1024)).unwrap(), 1024);
        assert_eq!(validate_gateway_port(&json!(38084)).unwrap(), 38084);
        assert_eq!(validate_gateway_port(&json!(65535)).unwrap(), 65535);

        // Reject 0, < 1024, > 65535, negative, float, and string inputs.
        for bad in [
            json!(0),
            json!(1),
            json!(80),
            json!(1023),
            json!(65536),
            json!(70000),
            json!(-1),
            json!(38084.5),
            json!("38084"),
        ] {
            assert!(
                validate_gateway_port(&bad).is_err(),
                "expected port {bad} to be rejected"
            );
        }
    }
}
