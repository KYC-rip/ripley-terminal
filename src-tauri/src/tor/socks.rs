//! Loopback SOCKS5 proxies over isolated `arti_client::TorClient` instances.
//!
//! Security & Circuit-Isolation Architecture (F-208):
//!   1. **Authenticated Multi-Scope Listener (`ensure_auth_listener`)**:
//!      Binds `127.0.0.1:0` and strictly requires RFC 1929 Username/Password auth
//!      (`0x02`), rejecting unauthenticated local sockets with `[0x05, 0xFF]` and
//!      enforcing a 10 s handshake timeout so hung sockets never leak tasks.
//!      Verifies the per-launch 128-bit secret token in constant time and maps the
//!      SOCKS5 `username` (`<scope>`) to a dedicated `TorClient::isolated_client()`
//!      in `TorState`'s bounded LRU pool.
//!   2. **Per-Scope Ephemeral WebView Listeners (`ensure_webview_listener`)**:
//!      `tauri-runtime-wry` (`ProxyEndpoint { host, port }`) and Android's
//!      `androidx.webkit.ProxyController` strip/reject credentials in `socks5://`
//!      proxy rules. To preserve 100% WebView Tor reliability across macOS, Windows,
//!      Linux, and Android while guaranteeing strict stream/circuit isolation between
//!      `main`, `xapp`, and `browser` domains, each active WebView surface gets its
//!      own ephemeral `127.0.0.1:0` listener backed by its own `isolated_client()`,
//!      with `"browser-embed"` and `"browser-win"` dynamically isolating circuits per
//!      active top-level domain (`"browser:<domain>"`), and tearing down listeners
//!      immediately when the view closes or `routingMode != "tor"`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, RwLock};

use super::{TorInner, TorStatus};

/// Maximum duration allowed for the SOCKS5 greeting + auth + CONNECT header phase.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time a WebView socket arriving during initial Arti bootstrap waits for traffic-ready.
const BOOTSTRAP_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
/// Cap on simultaneous ephemeral WebView listeners.
const MAX_WEBVIEW_LISTENERS: usize = 16;

static TOR_READY: AtomicBool = AtomicBool::new(false);
static AUTH_SOCKS_PORT: AtomicU16 = AtomicU16::new(0);

struct ListenerHandle {
    port: u16,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

static AUTH_LISTENER: LazyLock<Mutex<Option<ListenerHandle>>> =
    LazyLock::new(|| Mutex::new(None));
static WEBVIEW_LISTENERS: LazyLock<Mutex<HashMap<String, ListenerHandle>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static EMBED_DOMAIN: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
static EMBED_TAB_DOMAINS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static WIN_BROWSER_DOMAIN: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

/// Constant-time byte comparison for the per-launch 128-bit SOCKS5 auth token.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sanitize_scope(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "default".to_string();
    }
    trimmed
        .chars()
        .take(96)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Record the active top-level domain for the embedded Browser (`ros-embed`) so
/// in-webview navigations switch to a domain-isolated `TorClient::isolated_client()`.
pub fn set_embed_domain(host: Option<&str>) {
    if let Ok(mut g) = EMBED_DOMAIN.lock() {
        *g = host
            .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty());
    }
}

/// Record the active top-level domain for a specific embedded Browser tab (`browser-embed:<tab_key>`).
pub fn set_embed_tab_domain(tab_key: &str, host: Option<&str>) {
    set_embed_domain(host);
    let clean_key = sanitize_scope(tab_key);
    let clean_host = host
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    if let Ok(mut map) = EMBED_TAB_DOMAINS.lock() {
        match clean_host {
            Some(h) => {
                map.insert(clean_key, h);
            }
            None => {
                map.remove(&clean_key);
            }
        }
    }
}

/// Remove a closed or evicted Browser tab's domain entry without clearing the shared
/// `EMBED_DOMAIN` used by remaining active tabs on the shared WebView data store.
pub fn clear_embed_tab_domain(tab_key: &str) {
    let clean_key = sanitize_scope(tab_key);
    if let Ok(mut map) = EMBED_TAB_DOMAINS.lock() {
        map.remove(&clean_key);
    }
}

/// Record the active top-level domain for the standalone native Browser window.
pub fn set_browser_win_domain(host: Option<&str>) {
    if let Ok(mut g) = WIN_BROWSER_DOMAIN.lock() {
        *g = host
            .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty());
    }
}

fn effective_webview_isolation_key(listener_scope: &str) -> String {
    if let Some(tab_key) = listener_scope.strip_prefix("browser-embed:") {
        let clean_tab = sanitize_scope(tab_key);
        let dom = EMBED_TAB_DOMAINS
            .lock()
            .ok()
            .and_then(|m| m.get(&clean_tab).cloned())
            .unwrap_or_else(|| "default".to_string());
        return format!("browser:{clean_tab}:{}", sanitize_scope(&dom));
    }
    match listener_scope {
        "browser-embed" => {
            let dom = EMBED_DOMAIN
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "default".to_string());
            format!("browser:{}", sanitize_scope(&dom))
        }
        "browser-win" => {
            let dom = WIN_BROWSER_DOMAIN
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "default".to_string());
            format!("browser-win:{}", sanitize_scope(&dom))
        }
        other => sanitize_scope(other),
    }
}

/// Mark Tor connected/disconnected for readiness checks.
pub(crate) fn set_tor_ready(ready: bool) {
    TOR_READY.store(ready, Ordering::SeqCst);
}

/// True once Arti has bootstrapped and is ready to carry traffic.
pub fn is_tor_ready() -> bool {
    TOR_READY.load(Ordering::SeqCst)
}

/// Returns the default WebView loopback SOCKS5 port when Tor is connected (0 until ready).
/// On Android this is the dedicated `"android-webview"` isolated listener; on Desktop it
/// returns the authenticated listener port (non-zero readiness indicator; Desktop WebViews
/// bind per-surface ports via `ensure_webview_listener`).
pub fn socks_port() -> u16 {
    if !is_tor_ready() {
        return 0;
    }
    #[cfg(target_os = "android")]
    {
        let p = webview_socks_port("android-webview");
        if p != 0 {
            return p;
        }
    }
    AUTH_SOCKS_PORT.load(Ordering::SeqCst)
}

/// Port of the RFC 1929 authenticated multi-scope SOCKS5 listener (0 if stopped).
pub fn auth_socks_port() -> u16 {
    AUTH_SOCKS_PORT.load(Ordering::SeqCst)
}

/// Current port of a named WebView scope listener (`"main"`, `"xapp"`, `"browser-embed"`, etc.),
/// or 0 if that scope has no active listener.
pub fn webview_socks_port(scope: &str) -> u16 {
    let key = sanitize_scope(scope);
    WEBVIEW_LISTENERS
        .lock()
        .ok()
        .and_then(|m| m.get(&key).map(|h| h.port))
        .unwrap_or(0)
}

/// Start (idempotently) the RFC 1929 (`0x02`) authenticated loopback SOCKS5 listener.
pub fn ensure_auth_listener(inner: Arc<RwLock<TorInner>>) -> Result<u16, String> {
    let mut guard = AUTH_LISTENER
        .lock()
        .map_err(|_| "socks lock poisoned".to_string())?;
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.port);
    }
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0u16))
        .map_err(|e| format!("auth socks bind failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("auth socks nonblocking failed: {e}"))?;
    let port = std_listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();
    let (tx, mut rx) = oneshot::channel::<()>();

    tauri::async_runtime::spawn(async move {
        let Ok(listener) = TcpListener::from_std(std_listener) else {
            return;
        };
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((sock, _)) => {
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                if let Err(e) = serve_authenticated(sock, inner).await {
                                    log::debug!("[tor-socks-auth] conn ended: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            log::warn!("[tor-socks-auth] accept failed: {e}");
                            break;
                        }
                    }
                }
            }
        }
    });

    AUTH_SOCKS_PORT.store(port, Ordering::SeqCst);
    *guard = Some(ListenerHandle {
        port,
        shutdown_tx: Some(tx),
    });
    log::info!("[tor-socks] authenticated SOCKS5 listener on 127.0.0.1:{port}");
    Ok(port)
}

/// Ensure a dedicated ephemeral `127.0.0.1:0` SOCKS5 listener for a specific WebView
/// scope (`"main"`, `"xapp"`, `"browser-embed"`, `"browser-win"`, `"android-webview"`).
/// Synchronous bind so `desktop.rs` `setup()` can attach `.proxy_url(...)` to `main_win`
/// before async Arti bootstrap finishes.
pub fn ensure_webview_listener(inner: Arc<RwLock<TorInner>>, scope: &str) -> Result<u16, String> {
    let key = sanitize_scope(scope);
    let mut guard = WEBVIEW_LISTENERS
        .lock()
        .map_err(|_| "webview socks lock poisoned".to_string())?;
    if let Some(existing) = guard.get(&key) {
        return Ok(existing.port);
    }
    if guard.len() >= MAX_WEBVIEW_LISTENERS {
        // Evict one non-main listener if at cap.
        if let Some(evict_key) = guard
            .keys()
            .find(|k| k.as_str() != "main" && k.as_str() != "android-webview")
            .cloned()
        {
            if let Some(mut old) = guard.remove(&evict_key) {
                if let Some(tx) = old.shutdown_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
    }

    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0u16))
        .map_err(|e| format!("webview socks bind ({key}) failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("webview socks nonblocking ({key}) failed: {e}"))?;
    let port = std_listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();
    let (tx, mut rx) = oneshot::channel::<()>();
    let scope_for_task = key.clone();

    tauri::async_runtime::spawn(async move {
        let Ok(listener) = TcpListener::from_std(std_listener) else {
            return;
        };
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((sock, _)) => {
                            let inner = inner.clone();
                            let sc = scope_for_task.clone();
                            tokio::spawn(async move {
                                if let Err(e) = serve_scoped_webview(sock, inner, &sc).await {
                                    log::debug!("[tor-socks:{sc}] conn ended: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            log::warn!("[tor-socks:{scope_for_task}] accept failed: {e}");
                            break;
                        }
                    }
                }
            }
        }
    });

    guard.insert(
        key.clone(),
        ListenerHandle {
            port,
            shutdown_tx: Some(tx),
        },
    );
    log::info!("[tor-socks] isolated WebView SOCKS5 ({key}) listening on 127.0.0.1:{port}");
    Ok(port)
}

/// Tear down one named WebView scope listener immediately (e.g. when `xapp` or `ros-embed` closes).
pub fn stop_webview_listener(scope: &str) {
    let key = sanitize_scope(scope);
    if key == "browser-embed" {
        set_embed_domain(None);
    } else if let Some(tab_key) = key.strip_prefix("browser-embed:") {
        if let Ok(mut map) = EMBED_TAB_DOMAINS.lock() {
            map.remove(tab_key);
        }
    } else if key == "browser-win" {
        set_browser_win_domain(None);
    }
    if let Ok(mut guard) = WEBVIEW_LISTENERS.lock() {
        if let Some(mut handle) = guard.remove(&key) {
            if let Some(tx) = handle.shutdown_tx.take() {
                let _ = tx.send(());
            }
            log::info!(
                "[tor-socks] stopped isolated WebView SOCKS5 ({key}) on 127.0.0.1:{}",
                handle.port
            );
        }
    }
}

/// Tear down all per-tab embedded Browser WebView SOCKS5 listeners (`browser-embed` + `browser-embed:*`).
pub fn stop_all_embed_webview_listeners() {
    set_embed_domain(None);
    if let Ok(mut map) = EMBED_TAB_DOMAINS.lock() {
        map.clear();
    }
    if let Ok(mut guard) = WEBVIEW_LISTENERS.lock() {
        let keys: Vec<String> = guard
            .keys()
            .filter(|k| k.as_str() == "browser-embed" || k.starts_with("browser-embed:"))
            .cloned()
            .collect();
        for k in keys {
            if let Some(mut handle) = guard.remove(&k) {
                if let Some(tx) = handle.shutdown_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
    }
}

/// Stop all loopback Tor SOCKS5 listeners (called when Tor disconnects or `routingMode != "tor"`).
/// Does NOT clear `TOR_READY`: `TOR_READY` tracks Arti bootstrap connectivity (owned by
/// `TorState::connect`/`disconnect`), whereas listeners may be paused while `routingMode != "tor"`
/// and re-bound via `TorState::ensure_socks_listeners_if_connected` when switching back to `"tor"`.
/// When `keep_main` is true, keeps `"main"` bound so Desktop's primary window retains its startup
/// fail-closed proxy endpoint across a Tor restart.
pub fn stop_all_listeners(keep_main: bool) {
    AUTH_SOCKS_PORT.store(0, Ordering::SeqCst);
    if let Ok(mut g) = AUTH_LISTENER.lock() {
        if let Some(mut h) = g.take() {
            if let Some(tx) = h.shutdown_tx.take() {
                let _ = tx.send(());
            }
        }
    }
    if let Ok(mut guard) = WEBVIEW_LISTENERS.lock() {
        let keys: Vec<String> = guard
            .keys()
            .filter(|k| !(keep_main && k.as_str() == "main"))
            .cloned()
            .collect();
        for k in keys {
            if let Some(mut h) = guard.remove(&k) {
                if let Some(tx) = h.shutdown_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
    }
    set_embed_domain(None);
    if let Ok(mut map) = EMBED_TAB_DOMAINS.lock() {
        map.clear();
    }
    set_browser_win_domain(None);
}

fn is_blocked_socks_destination(host: &str, port: u16) -> bool {
    if port == 0 {
        return true;
    }
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if clean.is_empty()
        || clean == "localhost"
        || clean.ends_with(".localhost")
        || clean.ends_with(".local")
        || clean.ends_with(".internal")
        || clean.ends_with(".lan")
    {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return !is_public_socks_ip(ip);
    }
    false
}

fn is_public_socks_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && (18..=19).contains(&b)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_socks_ip(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// Read the SOCKS5 CONNECT request header (`VER CMD RSV ATYP ADDR PORT`) after auth.
async fn read_connect_target(sock: &mut TcpStream) -> Result<(String, u16), String> {
    let mut req = [0u8; 4];
    sock.read_exact(&mut req).await.map_err(|e| e.to_string())?;
    if req[0] != 0x05 {
        return Err("bad socks5 request version".into());
    }
    if req[1] != 0x01 {
        let _ = sock
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err("only CONNECT supported".into());
    }
    let host = match req[3] {
        0x01 => {
            let mut a = [0u8; 4];
            sock.read_exact(&mut a).await.map_err(|e| e.to_string())?;
            format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
        }
        0x03 => {
            let mut n = [0u8; 1];
            sock.read_exact(&mut n).await.map_err(|e| e.to_string())?;
            if n[0] == 0 {
                return Err("empty domain".into());
            }
            let mut d = vec![0u8; n[0] as usize];
            sock.read_exact(&mut d).await.map_err(|e| e.to_string())?;
            String::from_utf8_lossy(&d).into_owned()
        }
        0x04 => {
            let mut a = [0u8; 16];
            sock.read_exact(&mut a).await.map_err(|e| e.to_string())?;
            std::net::Ipv6Addr::from(a).to_string()
        }
        _ => {
            let _ = sock
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err("bad ATYP".into());
        }
    };
    let mut pb = [0u8; 2];
    sock.read_exact(&mut pb).await.map_err(|e| e.to_string())?;
    let port = u16::from_be_bytes(pb);
    Ok((host, port))
}

/// Perform RFC 1929 (`0x02`) authenticated SOCKS5 handshake within `HANDSHAKE_TIMEOUT`.
/// Returns `(isolation_scope, target_host, target_port)` on success.
async fn handshake_authenticated(
    sock: &mut TcpStream,
    expected_token: &[u8],
) -> Result<(String, String, u16), String> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).await.map_err(|e| e.to_string())?;
        if hdr[0] != 0x05 {
            return Err("not socks5".into());
        }
        let mut methods = vec![0u8; hdr[1] as usize];
        sock.read_exact(&mut methods)
            .await
            .map_err(|e| e.to_string())?;
        if !methods.contains(&0x02) {
            let _ = sock.write_all(&[0x05, 0xFF]).await;
            return Err("unauthenticated local client rejected (0x02 required)".into());
        }
        sock.write_all(&[0x05, 0x02])
            .await
            .map_err(|e| e.to_string())?;

        // RFC 1929 subnegotiation: VER(0x01) ULEN UNAME PLEN PASSWD
        let mut ver_ulen = [0u8; 2];
        sock.read_exact(&mut ver_ulen)
            .await
            .map_err(|e| e.to_string())?;
        if ver_ulen[0] != 0x01 {
            let _ = sock.write_all(&[0x01, 0x01]).await;
            return Err("bad RFC 1929 auth version".into());
        }
        let ulen = ver_ulen[1] as usize;
        let mut uname = vec![0u8; ulen];
        if ulen > 0 {
            sock.read_exact(&mut uname)
                .await
                .map_err(|e| e.to_string())?;
        }
        let mut plen_buf = [0u8; 1];
        sock.read_exact(&mut plen_buf)
            .await
            .map_err(|e| e.to_string())?;
        let plen = plen_buf[0] as usize;
        let mut passwd = zeroize::Zeroizing::new(vec![0u8; plen]);
        if plen > 0 {
            sock.read_exact(&mut passwd)
                .await
                .map_err(|e| e.to_string())?;
        }

        // Accept either `user=<scope>, pass=<token>` (preferred) or `user=<token>, pass=""`.
        let token_ok = (!expected_token.is_empty() && ct_eq(&passwd, expected_token))
            || (plen == 0 && !expected_token.is_empty() && ct_eq(&uname, expected_token));
        if !token_ok {
            let _ = sock.write_all(&[0x01, 0x01]).await;
            return Err("invalid SOCKS5 launch token".into());
        }
        sock.write_all(&[0x01, 0x00])
            .await
            .map_err(|e| e.to_string())?;

        let raw_scope = if plen == 0 {
            "default".to_string()
        } else {
            String::from_utf8_lossy(&uname).into_owned()
        };
        let scope = sanitize_scope(&raw_scope);
        let (host, port) = read_connect_target(sock).await?;
        Ok((scope, host, port))
    })
    .await
    .map_err(|_| "SOCKS5 auth handshake timed out".to_string())?
}

/// Perform WebView SOCKS5 handshake within `HANDSHAKE_TIMEOUT` (accepts `0x00` or `0x02` if offered).
async fn handshake_webview(
    sock: &mut TcpStream,
    expected_token: &[u8],
) -> Result<(String, u16), String> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).await.map_err(|e| e.to_string())?;
        if hdr[0] != 0x05 {
            return Err("not socks5".into());
        }
        let mut methods = vec![0u8; hdr[1] as usize];
        sock.read_exact(&mut methods)
            .await
            .map_err(|e| e.to_string())?;
        if methods.contains(&0x02) {
            sock.write_all(&[0x05, 0x02])
                .await
                .map_err(|e| e.to_string())?;
            let mut ver_ulen = [0u8; 2];
            sock.read_exact(&mut ver_ulen)
                .await
                .map_err(|e| e.to_string())?;
            if ver_ulen[0] != 0x01 {
                let _ = sock.write_all(&[0x01, 0x01]).await;
                return Err("bad RFC 1929 auth version".into());
            }
            let mut uname = vec![0u8; ver_ulen[1] as usize];
            if !uname.is_empty() {
                sock.read_exact(&mut uname)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.map_err(|e| e.to_string())?;
            let mut passwd = zeroize::Zeroizing::new(vec![0u8; plen[0] as usize]);
            if !passwd.is_empty() {
                sock.read_exact(&mut passwd)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let ok = (!expected_token.is_empty() && ct_eq(&passwd, expected_token))
                || (passwd.is_empty()
                    && !expected_token.is_empty()
                    && ct_eq(&uname, expected_token));
            if !ok {
                let _ = sock.write_all(&[0x01, 0x01]).await;
                return Err("invalid SOCKS5 launch token".into());
            }
            sock.write_all(&[0x01, 0x00])
                .await
                .map_err(|e| e.to_string())?;
        } else if methods.contains(&0x00) {
            sock.write_all(&[0x05, 0x00])
                .await
                .map_err(|e| e.to_string())?;
        } else {
            let _ = sock.write_all(&[0x05, 0xFF]).await;
            return Err("no supported SOCKS5 auth method".into());
        }
        read_connect_target(sock).await
    })
    .await
    .map_err(|_| "SOCKS5 handshake timed out".to_string())?
}

async fn resolve_isolated_client_waiting(
    inner: &Arc<RwLock<TorInner>>,
    isolation_key: &str,
) -> Option<arti_client::TorClient<tor_rtcompat::PreferredRuntime>> {
    let deadline = tokio::time::Instant::now() + BOOTSTRAP_WAIT_TIMEOUT;
    loop {
        {
            let mut guard = inner.write().await;
            if let Some(c) = guard.get_or_create_scoped_client(isolation_key) {
                return Some(c);
            }
            if !matches!(guard.status, TorStatus::Bootstrapping { .. }) {
                return None;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn tunnel_over_isolated_tor(
    mut sock: TcpStream,
    inner: Arc<RwLock<TorInner>>,
    isolation_key: &str,
    host: String,
    port: u16,
) -> Result<(), String> {
    if is_blocked_socks_destination(&host, port) {
        let _ = sock
            .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await; // connection not allowed by ruleset
        return Err(format!("blocked private/loopback SOCKS target {host}:{port}"));
    }
    let client = match resolve_isolated_client_waiting(&inner, isolation_key).await {
        Some(c) => c,
        None => {
            let _ = sock
                .write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await; // network unreachable (fail-closed)
            return Err("Tor not connected".into());
        }
    };
    let mut stream = match client.connect((host.as_str(), port)).await {
        Ok(s) => s,
        Err(e) => {
            let _ = sock
                .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(format!("Tor connect {host}:{port} failed: {e}"));
        }
    };
    sock.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|e| e.to_string())?;
    copy_bidirectional(&mut sock, &mut stream)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn serve_authenticated(mut sock: TcpStream, inner: Arc<RwLock<TorInner>>) -> Result<(), String> {
    let token = inner.read().await.launch_token.clone();
    let (scope, host, port) = handshake_authenticated(&mut sock, token.as_bytes()).await?;
    tunnel_over_isolated_tor(sock, inner, &scope, host, port).await
}

async fn serve_scoped_webview(
    mut sock: TcpStream,
    inner: Arc<RwLock<TorInner>>,
    listener_scope: &str,
) -> Result<(), String> {
    let token = inner.read().await.launch_token.clone();
    let (host, port) = handshake_webview(&mut sock, token.as_bytes()).await?;
    let isolation_key = effective_webview_isolation_key(listener_scope);
    tunnel_over_isolated_tor(sock, inner, &isolation_key, host, port).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn authenticated_socks5_rejects_no_auth_and_wrong_token_and_accepts_valid_token() {
        let token = b"0123456789abcdef0123456789abcdef";

        // 1. Unauthenticated client offering only 0x00 -> rejected with [0x05, 0xFF].
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            handshake_authenticated(&mut s, token).await
        });
        let mut cli = TcpStream::connect(addr).await.unwrap();
        cli.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut reply = [0u8; 2];
        cli.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0xFF]);
        assert!(srv.await.unwrap().is_err());

        // 2. Client offering 0x02 with WRONG password token -> rejected with [0x01, 0x01].
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            handshake_authenticated(&mut s, token).await
        });
        let mut cli = TcpStream::connect(addr).await.unwrap();
        cli.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        cli.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x02]);
        // RFC 1929: ver=1, ulen=4 ("xapp"), plen=32 (wrong token)
        let mut auth_pkt = vec![0x01, 4];
        auth_pkt.extend_from_slice(b"xapp");
        auth_pkt.push(32);
        auth_pkt.extend_from_slice(b"ffffffffffffffffffffffffffffffff");
        cli.write_all(&auth_pkt).await.unwrap();
        cli.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x01, 0x01]);
        assert!(srv.await.unwrap().is_err());

        // 3. Valid `browser-proton.me:<token>` + CONNECT example.onion:80 -> accepted & scoped!
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            handshake_authenticated(&mut s, token).await
        });
        let mut cli = TcpStream::connect(addr).await.unwrap();
        cli.write_all(&[0x05, 0x02, 0x00, 0x02]).await.unwrap();
        cli.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x02]);
        let scope_bytes = b"browser:Proton.me";
        let mut auth_pkt = vec![0x01, scope_bytes.len() as u8];
        auth_pkt.extend_from_slice(scope_bytes);
        auth_pkt.push(token.len() as u8);
        auth_pkt.extend_from_slice(token);
        cli.write_all(&auth_pkt).await.unwrap();
        cli.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x01, 0x00]);
        // CONNECT (0x01) domain (0x03) "example.onion" port 80
        let host = b"example.onion";
        let mut conn_pkt = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        conn_pkt.extend_from_slice(host);
        conn_pkt.extend_from_slice(&80u16.to_be_bytes());
        cli.write_all(&conn_pkt).await.unwrap();
        let (parsed_scope, parsed_host, parsed_port) = srv.await.unwrap().unwrap();
        assert_eq!(parsed_scope, "browser:proton.me");
        assert_eq!(parsed_host, "example.onion");
        assert_eq!(parsed_port, 80);
    }

    #[test]
    fn blocks_private_and_loopback_socks_destinations_and_allows_public_and_onion() {
        assert!(is_blocked_socks_destination("127.0.0.1", 8080));
        assert!(is_blocked_socks_destination("[::1]", 8080));
        assert!(is_blocked_socks_destination("localhost.", 80));
        assert!(is_blocked_socks_destination("192.168.1.1", 80));
        assert!(is_blocked_socks_destination("10.0.0.1", 80));
        assert!(is_blocked_socks_destination("example.com", 0));
        assert!(!is_blocked_socks_destination("example.com", 443));
        assert!(!is_blocked_socks_destination(
            "kycripxmrmlmkfaqf4hwchilhtrp36nu6vyjoh3e7rmsgmyylxfm25ad.onion",
            80
        ));
    }

    #[test]
    fn stop_all_listeners_preserves_tor_ready_and_isolates_per_tab_domains() {
        set_tor_ready(true);
        set_embed_tab_domain("tab-1", Some("duckduckgo.com"));
        set_embed_tab_domain("tab-2", Some("xmr.club"));
        assert_eq!(
            effective_webview_isolation_key("browser-embed:tab-1"),
            "browser:tab-1:duckduckgo.com"
        );
        assert_eq!(
            effective_webview_isolation_key("browser-embed:tab-2"),
            "browser:tab-2:xmr.club"
        );

        stop_webview_listener("browser-embed:tab-1");
        assert_eq!(
            effective_webview_isolation_key("browser-embed:tab-1"),
            "browser:tab-1:default"
        );
        assert_eq!(
            effective_webview_isolation_key("browser-embed:tab-2"),
            "browser:tab-2:xmr.club"
        );

        // Stopping SOCKS listeners when leaving Tor mode must NOT mark Arti disconnected.
        stop_all_listeners(false);
        assert!(is_tor_ready());
        set_tor_ready(false);
    }
}
