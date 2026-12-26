//! The loopback HTTP server + its runtime state. See `mod.rs` for the security model.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;

use crate::wallet::WalletState;

/// Hard cap on JSON request bodies accepted by the loopback gateway (64 KiB).
const MAX_JSON_BODY_BYTES: usize = 64 * 1024;
/// Bound on how long `stop()` waits for the accept loop to exit before aborting it.
const STOP_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Persisted gateway config (stored under `agent_config` in config.json). camelCase to
/// round-trip cleanly with the renderer's `platform.agent` bridge.
#[derive(Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub enabled: bool,
    pub port: u16,
    #[serde(rename = "apiKey")]
    pub api_key: String,
    /// The armed transfer grant the agent may spend within. `None` → read-only gateway.
    #[serde(rename = "boundGrantId")]
    pub bound_grant_id: Option<String>,
    /// Which account the gateway serves (balance / invoice subaddresses).
    #[serde(rename = "accountIndex")]
    pub account_index: u32,
}

impl AgentConfig {
    fn fresh() -> Self {
        Self {
            enabled: false,
            port: 38084,
            api_key: gen_key(),
            bound_grant_id: None,
            account_index: 0,
        }
    }
}

/// A fresh access key (`RG-<24 hex>`). Rotating severs any agent still holding the old one.
pub fn gen_key() -> String {
    let mut b = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut b);
    format!("RG-{}", hex::encode(b).to_uppercase())
}

struct Runtime {
    config: AgentConfig,
    running: bool,
    /// Set to `true` to signal the accept loop to stop; taken on stop.
    shutdown: Option<watch::Sender<bool>>,
    /// Handle to the spawned accept loop so `stop()` can deterministically await exit.
    accept_task: Option<JoinHandle<()>>,
}

/// Tauri-managed runtime state for the gateway.
pub struct AgentGatewayState {
    inner: Mutex<Runtime>,
}

impl AgentGatewayState {
    pub fn new(config: AgentConfig) -> Self {
        Self {
            inner: Mutex::new(Runtime {
                config,
                running: false,
                shutdown: None,
                accept_task: None,
            }),
        }
    }

    pub async fn config(&self) -> AgentConfig {
        self.inner.lock().await.config.clone()
    }

    pub async fn is_running(&self) -> bool {
        self.inner.lock().await.running
    }

    pub async fn set_config(&self, cfg: AgentConfig) {
        self.inner.lock().await.config = cfg;
    }

    /// Signal the accept loop and join its `JoinHandle` (with a bounded timeout + abort
    /// fallback) so `is_running()` is deterministically `false` and the listener socket
    /// is released before returning.
    pub async fn stop_and_join(&self) {
        let (tx, handle) = {
            let mut rt = self.inner.lock().await;
            (rt.shutdown.take(), rt.accept_task.take())
        };
        if let Some(tx) = tx {
            let _ = tx.send(true);
        }
        if let Some(mut handle) = handle {
            if tokio::time::timeout(STOP_JOIN_TIMEOUT, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
        let mut rt = self.inner.lock().await;
        rt.running = false;
        rt.shutdown = None;
        rt.accept_task = None;
    }
}

/// Constant-time byte compare for the API key, so a same-host attacker can't time the
/// key out byte-by-byte. Length differing short-circuits (a length oracle is harmless here).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

static ACTIVITY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Piconero → decimal XMR string (full 12-dp precision, no rounding).
fn format_atomic(a: u64) -> String {
    format!("{}.{:012}", a / 1_000_000_000_000, a % 1_000_000_000_000)
}

/// Push one line to the renderer's live activity feed (`platform.agent.onActivity`).
fn activity(app: &AppHandle, kind: &str, msg: &str, ok: bool) {
    let seq = ACTIVITY_SEQ.fetch_add(1, Ordering::Relaxed);
    let _ = app.emit(
        "agent-activity",
        json!({
            "id": format!("{}-{}", now_ms(), seq),
            "type": kind.to_uppercase(),
            "msg": msg,
            "status": if ok { "ok" } else { "fail" },
            "timestamp": now_ms(),
        }),
    );
}

/// Read config.json's `agent_config` at startup, or mint a fresh default (with a new key).
pub fn load_config(app: &AppHandle) -> AgentConfig {
    if let Ok(dir) = crate::paths::data_dir(app) {
        let path = dir.join("config.json");
        if let Ok(data) = crate::paths::read_confined_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
                if let Some(a) = v.get("agent_config") {
                    if let Ok(cfg) = serde_json::from_value::<AgentConfig>(a.clone()) {
                        return cfg;
                    }
                }
            }
        }
    }
    AgentConfig::fresh()
}

/// Persist `agent_config` into config.json, merging over whatever is already there.
/// Serialized with `paths::config_lock()` and written via confined atomic I/O (0o600).
pub fn persist_config(app: &AppHandle, cfg: &AgentConfig) -> Result<(), String> {
    let _guard = crate::paths::config_lock()
        .lock()
        .map_err(|_| "config lock poisoned".to_string())?;
    let dir = crate::paths::data_dir(app).map_err(|e| format!("no app data dir: {e}"))?;
    let path = dir.join("config.json");
    let mut root: serde_json::Value = if crate::paths::is_portable() {
        match crate::paths::read_confined_to_string_optional(&path)? {
            Some(raw) => {
                let v: serde_json::Value = serde_json::from_str(&raw)
                    .map_err(|e| format!("existing config.json parse error: {e}"))?;
                if !v.is_object() {
                    return Err("existing config.json is not a JSON object".into());
                }
                v
            }
            None => json!({}),
        }
    } else {
        // Preserve exact standard-mode recovery on invalid UTF-8 / malformed JSON,
        // and leave valid non-object JSON untouched (since `as_object_mut()` below is a no-op).
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
            .unwrap_or_else(|| json!({}))
    };
    if let Some(obj) = root.as_object_mut() {
        obj.insert(
            "agent_config".to_string(),
            serde_json::to_value(cfg).map_err(|e| e.to_string())?,
        );
    }
    let data = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    crate::paths::write_atomic_confined(&path, data.as_bytes(), true)
        .map_err(|e| format!("commit config: {e}"))
}

/// Start the loopback server if it isn't already running. Idempotent.
pub async fn start(app: AppHandle) -> Result<(), String> {
    let gw = app.state::<AgentGatewayState>();
    let mut rt = gw.inner.lock().await;
    if rt.running {
        return Ok(());
    }
    let port = rt.config.port;
    if !(1024..=65535).contains(&port) {
        return Err(format!(
            "Invalid gateway port {port}: must be in 1024..=65535"
        ));
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Failed to bind 127.0.0.1:{port}: {e}"))?;

    let (tx, mut rx) = watch::channel(false);
    let app2 = app.clone();
    let handle = tokio::spawn(async move {
        loop {
            if *rx.borrow() {
                break;
            }
            tokio::select! {
                res = rx.changed() => {
                    // Sender dropped (Err) or a stop was signalled (value true) → exit.
                    if res.is_err() || *rx.borrow() { break; }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let io = TokioIo::new(stream);
                            let app3 = app2.clone();
                            tokio::spawn(async move {
                                let service = service_fn(move |req| handle(req, app3.clone()));
                                let _ = http1::Builder::new().serve_connection(io, service).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        drop(listener);
        let gw = app2.state::<AgentGatewayState>();
        let mut rt = gw.inner.lock().await;
        rt.running = false;
        rt.shutdown = None;
        rt.accept_task = None;
        drop(rt);
        crate::emit_log(&app2, "Agent", "info", "🤖 Agent gateway stopped");
    });

    rt.running = true;
    rt.shutdown = Some(tx);
    rt.accept_task = Some(handle);
    drop(rt);

    crate::emit_log(
        &app,
        "Agent",
        "info",
        &format!("🤖 Agent gateway listening on 127.0.0.1:{port}"),
    );
    Ok(())
}

/// Stop the running server and deterministically join its accept loop before returning.
pub async fn stop(app: &AppHandle) {
    let gw = app.state::<AgentGatewayState>();
    gw.stop_and_join().await;
}

async fn handle(
    req: Request<Incoming>,
    app: AppHandle,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let gw = app.state::<AgentGatewayState>();
    let cfg = gw.config().await;

    // Auth: `Authorization: Bearer <key>` or `X-Agent-Key: <key>`.
    let provided = {
        let h = req.headers();
        h.get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.strip_prefix("Bearer ").unwrap_or(s).trim().to_string())
            .or_else(|| {
                h.get("x-agent-key")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.trim().to_string())
            })
    };
    let auth_ok = !cfg.api_key.is_empty()
        && provided
            .as_deref()
            .map(|p| ct_eq(p.as_bytes(), cfg.api_key.as_bytes()))
            .unwrap_or(false);

    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if !auth_ok {
        activity(&app, "auth", "Unauthorized request rejected", false);
        return Ok(json_resp(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Unauthorized" }),
        ));
    }

    match route(&app, &cfg, method, &path, req).await {
        Ok(resp) => Ok(resp),
        Err((code, msg)) => Ok(json_resp(code, json!({ "error": msg }))),
    }
}

async fn route(
    app: &AppHandle,
    cfg: &AgentConfig,
    method: Method,
    path: &str,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, (StatusCode, String)> {
    let state = app.state::<WalletState>();
    match (&method, path) {
        (&Method::GET, "/sync") => {
            let s = state.get_sync_status().await;
            activity(app, "sync", "Agent queried sync status", true);
            Ok(json_resp(
                StatusCode::OK,
                serde_json::to_value(s).unwrap_or_else(|_| json!({})),
            ))
        }
        (&Method::GET, "/balance") => {
            let tip = state.get_scan_height().await;
            let (total, unlocked) = state.balances_for_account(cfg.account_index, tip).await;
            activity(
                app,
                "balance",
                &format!("Agent queried balance (account #{})", cfg.account_index),
                true,
            );
            Ok(json_resp(
                StatusCode::OK,
                json!({
                    "account": cfg.account_index,
                    "balance": format_atomic(total),
                    "unlocked": format_atomic(unlocked),
                    "atomic": { "balance": total, "unlocked": unlocked }
                }),
            ))
        }
        (&Method::GET, "/network") => {
            let net = state.get_network().await;
            Ok(json_resp(
                StatusCode::OK,
                json!({ "network": format!("{:?}", net).to_lowercase() }),
            ))
        }
        (&Method::POST, "/subaddress") => {
            let body = read_json(req).await?;
            let label = body
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("AGENT_INVOICE")
                .to_string();
            let sub = state
                .create_subaddress(cfg.account_index, &label)
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            activity(
                app,
                "subaddress",
                &format!("Agent created invoice subaddress '{label}'"),
                true,
            );
            Ok(json_resp(
                StatusCode::OK,
                json!({ "address": sub.address, "index": sub.index, "label": label }),
            ))
        }
        (&Method::POST, "/transfer") => {
            // Spending is ONLY ever within a user-armed grant. No grant bound → refuse.
            let grant_id = cfg.bound_grant_id.clone().ok_or((
                StatusCode::FORBIDDEN,
                "no armed grant bound — the gateway is read-only until you bind a spend grant"
                    .to_string(),
            ))?;
            let body = read_json(req).await?;
            let to = body
                .get("address")
                .and_then(|v| v.as_str())
                .ok_or((StatusCode::BAD_REQUEST, "missing 'address'".to_string()))?
                .to_string();
            let amount = parse_transfer_amount(&body)?;
            let target_account = resolve_transfer_account(cfg.account_index, &body)?;

            let to_short = to.chars().take(8).collect::<String>();
            match crate::commands::transfer_grant::relay_transfer_grant(
                app.clone(),
                app.state::<WalletState>(),
                grant_id,
                to.clone(),
                amount.clone(),
                Some(target_account),
            )
            .await
            {
                Ok(txid) => {
                    let tx_short = txid.chars().take(8).collect::<String>();
                    activity(
                        app,
                        "transfer",
                        &format!("Agent paid {amount} XMR → {to_short}… (tx {tx_short}…)"),
                        true,
                    );
                    Ok(json_resp(
                        StatusCode::OK,
                        json!({ "status": "PAID", "txid": txid }),
                    ))
                }
                Err(e) => {
                    activity(app, "transfer", &format!("Transfer blocked: {e}"), false);
                    Err((StatusCode::BAD_REQUEST, e))
                }
            }
        }
        _ => Err((StatusCode::NOT_FOUND, "not found".to_string())),
    }
}

async fn read_json(req: Request<Incoming>) -> Result<serde_json::Value, (StatusCode, String)> {
    read_json_body(req.into_body()).await
}

async fn read_json_body<B>(body: B) -> Result<serde_json::Value, (StatusCode, String)>
where
    B: hyper::body::Body<Data = Bytes> + Send,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let bytes = Limited::new(body, MAX_JSON_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| {
            if e.downcast_ref::<LengthLimitError>().is_some() {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("request body exceeds {MAX_JSON_BODY_BYTES} byte limit"),
                )
            } else {
                (StatusCode::BAD_REQUEST, format!("body read error: {e}"))
            }
        })?
        .to_bytes();
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))
}

fn json_resp(code: StatusCode, body: serde_json::Value) -> Response<Full<Bytes>> {
    let data = serde_json::to_vec(&body).unwrap_or_default();
    Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(data)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::from_static(b"{}"))))
}

/// Extract a lossless XMR amount string from `/transfer` JSON: accepts a decimal string
/// (e.g. `"0.25"`, `"0.000000000001"`) or an exact unsigned integer (`1`), and rejects
/// floating-point JSON numbers (`0.25`, `1.0`) so IEEE-754 rounding never touches money.
fn parse_transfer_amount(body: &serde_json::Value) -> Result<String, (StatusCode, String)> {
    let raw = match body.get("amount") {
        None | Some(serde_json::Value::Null) => {
            return Err((StatusCode::BAD_REQUEST, "missing 'amount'".to_string()));
        }
        Some(v) => v,
    };
    let s = if let Some(str_val) = raw.as_str() {
        str_val.trim().to_string()
    } else if let Some(int_val) = raw.as_u64() {
        int_val.to_string()
    } else {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid 'amount': pass a decimal string (e.g. \"0.25\") or exact integer; floating-point JSON numbers are not allowed".to_string(),
        ));
    };
    let atomic = crate::wallet::transfer_ledger::parse_xmr(&s)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid 'amount': {e}")))?;
    if atomic == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid 'amount': amount must be greater than zero".to_string(),
        ));
    }
    Ok(s)
}

/// Validate optional `accountIndex` / `account_index` in an Agent Gateway `/transfer`
/// request body against the gateway's configured `account_index`. The returned account
/// is then checked atomically against the bound grant's `account_index` in
/// `relay_transfer_grant`.
fn resolve_transfer_account(
    gateway_account: u32,
    body: &serde_json::Value,
) -> Result<u32, (StatusCode, String)> {
    let raw = match (body.get("accountIndex"), body.get("account_index")) {
        (Some(a), Some(b)) if !a.is_null() && !b.is_null() && a != b => {
            return Err((
                StatusCode::BAD_REQUEST,
                "conflicting 'accountIndex' and 'account_index' fields".to_string(),
            ));
        }
        (Some(v), _) if !v.is_null() => Some(v),
        (_, Some(v)) if !v.is_null() => Some(v),
        _ => None,
    };
    if let Some(v) = raw {
        let req_acct = v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "invalid 'accountIndex' (must be a non-negative u32)".to_string(),
                )
            })?;
        if req_acct != gateway_account {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "requested account #{req_acct} does not match gateway account #{gateway_account}"
                ),
            ));
        }
    }
    Ok(gateway_account)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_transfer_account_enforces_gateway_account_scoping() {
        assert_eq!(resolve_transfer_account(2, &json!({})).unwrap(), 2);
        assert_eq!(
            resolve_transfer_account(2, &json!({ "accountIndex": 2 })).unwrap(),
            2
        );
        assert_eq!(
            resolve_transfer_account(2, &json!({ "account_index": 2 })).unwrap(),
            2
        );

        let (code, msg) = resolve_transfer_account(2, &json!({ "accountIndex": 0 })).unwrap_err();
        assert_eq!(code, StatusCode::FORBIDDEN);
        assert!(msg.contains("does not match"), "{msg}");

        let (code2, _) = resolve_transfer_account(2, &json!({ "accountIndex": -1 })).unwrap_err();
        assert_eq!(code2, StatusCode::BAD_REQUEST);

        let (code3, _) =
            resolve_transfer_account(2, &json!({ "accountIndex": 2, "account_index": 0 }))
                .unwrap_err();
        assert_eq!(code3, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn parse_transfer_amount_requires_lossless_string_or_integer() {
        assert_eq!(
            parse_transfer_amount(&json!({ "amount": "0.25" })).unwrap(),
            "0.25"
        );
        assert_eq!(
            parse_transfer_amount(&json!({ "amount": "0.000000000001" })).unwrap(),
            "0.000000000001"
        );
        assert_eq!(parse_transfer_amount(&json!({ "amount": 2 })).unwrap(), "2");

        // Floating-point JSON numbers must be rejected rather than converted via f64.
        for bad in [
            json!({}),
            json!({ "amount": null }),
            json!({ "amount": 0.25 }),
            json!({ "amount": 1.0 }),
            json!({ "amount": -1 }),
            json!({ "amount": 0 }),
            json!({ "amount": "0" }),
            json!({ "amount": "0.1234567890123" }),
            json!({ "amount": "not-a-number" }),
        ] {
            let (code, _) = parse_transfer_amount(&bad).unwrap_err();
            assert_eq!(code, StatusCode::BAD_REQUEST, "expected rejection for {bad}");
        }
    }

    #[tokio::test]
    async fn read_json_body_enforces_64kib_cap_and_json_resp_omits_wildcard_cors() {
        let empty = read_json_body(Full::new(Bytes::new())).await.unwrap();
        assert_eq!(empty, json!({}));

        let ok = read_json_body(Full::new(Bytes::from_static(br#"{"label":"INV"}"#)))
            .await
            .unwrap();
        assert_eq!(ok["label"], "INV");

        // Over 64 KiB body must fail closed with PAYLOAD_TOO_LARGE before JSON parsing.
        let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(MAX_JSON_BODY_BYTES + 1));
        let (code, msg) = read_json_body(Full::new(Bytes::from(oversized)))
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(msg.contains("byte limit"), "{msg}");

        // Responses must NOT expose wildcard CORS to arbitrary browser tabs.
        let resp = json_resp(StatusCode::OK, json!({ "ok": true }));
        assert!(
            resp.headers().get("access-control-allow-origin").is_none(),
            "wildcard Access-Control-Allow-Origin header must not be present"
        );
    }

    #[tokio::test]
    async fn stop_and_join_deterministically_unwinds_accept_loop_and_clears_running() {
        let state = std::sync::Arc::new(AgentGatewayState::new(AgentConfig::fresh()));
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let bound_addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);

        let state_bg = state.clone();
        let handle = tokio::spawn(async move {
            loop {
                if *rx.borrow() {
                    break;
                }
                tokio::select! {
                    res = rx.changed() => {
                        if res.is_err() || *rx.borrow() { break; }
                    }
                    accepted = listener.accept() => {
                        if accepted.is_err() { break; }
                    }
                }
            }
            drop(listener);
            let mut rt = state_bg.inner.lock().await;
            rt.running = false;
            rt.shutdown = None;
            rt.accept_task = None;
        });

        {
            let mut rt = state.inner.lock().await;
            rt.running = true;
            rt.shutdown = Some(tx);
            rt.accept_task = Some(handle);
        }
        assert!(state.is_running().await);

        // Immediately stop: must deterministically join the accept loop and free the port.
        state.stop_and_join().await;
        assert!(!state.is_running().await);

        // Port must already be released (re-bindable immediately with zero sleep).
        let rebound = TcpListener::bind(bound_addr).await;
        assert!(
            rebound.is_ok(),
            "port {bound_addr} should be immediately re-bindable after stop_and_join"
        );
    }
}
