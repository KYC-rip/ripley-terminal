use crate::tor::TorState;
use tauri::{AppHandle, State};

#[tauri::command]
pub async fn get_tor_status(state: State<'_, TorState>) -> Result<serde_json::Value, String> {
    let status = state.get_status().await;
    Ok(serde_json::to_value(status).map_err(|e| e.to_string())?)
}

/// Report the current Tor circuit's EXIT node (ip · country · city · org), fetched
/// over Tor. arti abstracts the guard/middle relays (privacy-by-design; its client
/// API doesn't expose a live stream's path), so the exit — what the internet sees —
/// is the meaningful, reliable datum for the circuit panel.
#[tauri::command]
pub async fn tor_circuit(state: State<'_, TorState>) -> Result<serde_json::Value, String> {
    let client = state
        .get_client()
        .await
        .ok_or_else(|| "Tor not connected".to_string())?;
    // Prefer ipinfo.io for city/country/org metadata, but fall back to Tor Project's
    // official check.torproject.org/api/ip whenever ipinfo rate-limits a Tor exit (429/403).
    if let Ok(body) = crate::tor::tor_get(&client, "https://ipinfo.io/json").await {
        if let Ok(info) = serde_json::from_slice::<serde_json::Value>(&body) {
            if info.get("ip").and_then(|v| v.as_str()).is_some() {
                return Ok(serde_json::json!({
                    "exit": {
                        "ip": info.get("ip").and_then(|v| v.as_str()),
                        "country": info.get("country").and_then(|v| v.as_str()),
                        "city": info.get("city").and_then(|v| v.as_str()),
                        "org": info.get("org").and_then(|v| v.as_str()),
                    }
                }));
            }
        }
    }
    let body = crate::tor::tor_get(&client, "https://check.torproject.org/api/ip").await?;
    let info: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "exit": {
            "ip": info.get("IP").and_then(|v| v.as_str()),
            "country": serde_json::Value::Null,
            "city": serde_json::Value::Null,
            "org": if info.get("IsTor").and_then(|v| v.as_bool()) == Some(true) {
                serde_json::Value::String("Tor Exit".to_string())
            } else {
                serde_json::Value::Null
            },
        }
    }))
}

#[tauri::command]
pub async fn restart_tor(app: AppHandle, state: State<'_, TorState>) -> Result<String, String> {
    crate::emit_log(&app, "Tor", "info", "🧅 Restarting Tor...");
    state.disconnect().await;
    match state.connect(&app).await {
        Ok(()) => {
            crate::emit_log(
                &app,
                "Tor",
                "success",
                "🧅 Tor reconnected — circuits refreshed",
            );
            Ok("Tor connected".to_string())
        }
        Err(e) => {
            crate::emit_log(&app, "Tor", "error", &format!("❌ Tor restart failed: {e}"));
            Err(e)
        }
    }
}
