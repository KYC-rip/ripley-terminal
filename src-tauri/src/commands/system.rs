//! Miscellaneous app/system commands: pick a skin background image, and check
//! GitHub for app updates.

use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tauri::{AppHandle, Manager};

use base64::Engine;
use tauri_plugin_dialog::DialogExt;

use crate::wallet::WalletState;
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};
use hickory_proto::serialize::binary::{BinDecodable, BinEncodable};
use monero_address::MoneroAddress;

/// DoH resolvers for OpenAlias (RFC 8484 binary wire format), tried in order.
/// Mullvad first — privacy-focused, no-logging, DNSSEC-validating. Since late 2026
/// Mullvad's DoH answers HTTP/2 only and drops HTTP/1.1, which our Tor / SOCKS
/// transport (`http_over_stream`, hyper http1-only) speaks; so DNS.SB — no-logging,
/// DNSSEC-validating, HTTP/1.1-capable — is the fallback. Quad9 is out: HTTP/2-only
/// too (505 over HTTP/1.1). A resolver is skipped only when it can't be reached or
/// its answer can't be parsed; a parsed answer (no record, AD=0, …) is final.
const OPENALIAS_DOH_ENDPOINTS: &[&str] = &[
    "https://dns.mullvad.net/dns-query",
    "https://doh.dns.sb/dns-query",
];

const RELEASES_LATEST: &str =
    "https://api.github.com/repos/KYC-rip/ripley-terminal/releases/latest";
const RELEASES_LIST: &str = "https://api.github.com/repos/KYC-rip/ripley-terminal/releases";
const MAX_BACKGROUND_BYTES: usize = 5 * 1024 * 1024;

/// Open a native file picker and return the chosen image as a base64 data URL
/// (the renderer stores it in config.skin_background). Returns None if the user
/// cancels; errors if the file is unreadable or exceeds 5 MB.
#[tauri::command]
pub async fn select_background_image(app: AppHandle) -> Result<Option<String>, String> {
    let picked = app
        .dialog()
        .file()
        .add_filter("Images", &["jpg", "jpeg", "png", "gif", "webp"])
        .blocking_pick_file();

    let Some(file) = picked else {
        return Ok(None); // user cancelled
    };
    let path = file.into_path().map_err(|e| format!("Invalid path: {e}"))?;
    let bytes = std::fs::read(&path).map_err(|e| format!("Failed to read image: {e}"))?;
    if bytes.len() > MAX_BACKGROUND_BYTES {
        return Err("Image exceeds the 5 MB limit".into());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_lowercase();
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/png",
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Some(format!("data:{};base64,{}", mime, b64)))
}

/// Check GitHub for a newer release. Routes through the configured uplink (Tor /
/// custom proxy / clearnet). Always returns gracefully: any failure (including a
/// Tor exit node blocked by GitHub) yields { success: false } so the UI simply
/// shows no update banner.
#[tauri::command]
pub async fn check_for_updates(app: AppHandle, include_prereleases: bool) -> Result<Value, String> {
    let url = if include_prereleases {
        RELEASES_LIST
    } else {
        RELEASES_LATEST
    };

    let fetched: Result<Vec<u8>, String> =
        match crate::wallet::scanner::read_routing_mode(&app).as_str() {
            "tor" => match app.state::<crate::tor::TorState>().get_fetch_client().await {
                Some(tor) => crate::tor::tor_get(&tor, url).await,
                None => Err("Tor not available".into()),
            },
            "custom" => {
                let proxy = crate::wallet::scanner::read_proxy_address(&app);
                if proxy.trim().is_empty() {
                    Err("No proxy address set".into())
                } else {
                    crate::tor::socks_get(&proxy, url).await
                }
            }
            _ => {
                // Clearnet via reqwest. GitHub requires a User-Agent.
                async {
                    let resp = reqwest::Client::new()
                        .get(url)
                        .header(
                            "User-Agent",
                            concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")),
                        )
                        .timeout(Duration::from_secs(10))
                        .send()
                        .await
                        .map_err(|e| e.to_string())?;
                    resp.bytes()
                        .await
                        .map(|b| b.to_vec())
                        .map_err(|e| e.to_string())
                }
                .await
            }
        };

    let bytes = match fetched {
        Ok(b) => b,
        Err(e) => return Ok(json!({ "success": false, "error": e })),
    };
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    // /releases returns an array (take the first); /releases/latest is an object.
    let release = if include_prereleases {
        parsed
            .as_array()
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        parsed
    };

    let tag = release
        .get("tag_name")
        .and_then(|t| t.as_str())
        .unwrap_or("");
    if tag.is_empty() {
        return Ok(json!({ "success": false, "error": "No release found" }));
    }
    let latest = tag.trim_start_matches('v');
    let current = env!("CARGO_PKG_VERSION");

    Ok(json!({
        "success": true,
        "hasUpdate": version_gt(latest, current),
        "latestVersion": latest,
        "releaseUrl": release.get("html_url").and_then(|u| u.as_str()).unwrap_or(""),
        "body": release.get("body").and_then(|b| b.as_str()).unwrap_or(""),
        "publishedAt": release.get("published_at").and_then(|p| p.as_str()).unwrap_or(""),
    }))
}

/// The kyc.rip API .onion mirror. In Tor/custom mode, api.kyc.rip requests are
/// rewritten to this hidden service so no exit node is used and nothing leaks the
/// user's IP. The onion serves the same API under a `/api` prefix (clearnet
/// `https://api.kyc.rip/v1/x` → `http://<onion>/api/v1/x`).
const KYC_API_ONION: &str = "kycripxmrmlmkfaqf4hwchilhtrp36nu6vyjoh3e7rmsgmyylxfm25ad.onion";
const FETCH_MAX_RESPONSE: usize = 32 * 1024 * 1024;
const FETCH_MAX_REQUEST: usize = 16 * 1024 * 1024;
/// Dedicated WKWebsiteDataStore for the Browser views on macOS 14+, keeping Browser
/// cookies and `proxyConfigurations` isolated from `main_win`'s `defaultDataStore`.
pub(crate) const BROWSER_STORE_ID: [u8; 16] = *b"ripley-brow-v1\0\0";

#[cfg(target_os = "macos")]
pub(crate) fn macos_has_custom_datastore() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().split('.').next()?.parse::<u32>().ok())
            .is_some_and(|major| major >= 14)
    })
}

/// Reset `proxyConfigurations` to an empty array on a dedicated macOS 14+ `WKWebsiteDataStore`
/// whenever a WebView opens in direct (clearnet) mode (`!has_proxy`). `wry` only writes
/// `proxyConfigurations` when `proxy_config` is `Some(...)`, which otherwise leaves the store
/// pointing at a stopped Tor/SOCKS port after a Tor -> Clearnet switch.
#[cfg(target_os = "macos")]
pub(crate) async fn reset_macos_datastore_proxy_if_direct(
    app: &AppHandle,
    store_id: [u8; 16],
    has_proxy: bool,
) {
    if has_proxy || crate::paths::is_portable() || !macos_has_custom_datastore() {
        return;
    }
    let clear_on_main = move |mtm: objc2::MainThreadMarker| {
        use objc2_foundation::{ns_string, NSArray, NSObject, NSObjectNSKeyValueCoding, NSUUID};
        use objc2_web_kit::WKWebsiteDataStore;
        let uuid = NSUUID::from_bytes(store_id);
        let empty = NSArray::<NSObject>::new();
        unsafe {
            let ds = WKWebsiteDataStore::dataStoreForIdentifier(&uuid, mtm);
            let _ = objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
                ds.setValue_forKey(Some(&empty), ns_string!("proxyConfigurations"));
            }));
        }
    };
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        clear_on_main(mtm);
        return;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    if app
        .run_on_main_thread(move || {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                clear_on_main(mtm);
            }
            let _ = tx.send(());
        })
        .is_ok()
    {
        let _ = rx.await;
    }
}

/// Choose the WebView SOCKS5 listener scope for an embedded Browser tab:
/// - On Windows, WebView2 allocates per-tab `userDataFolder`s when proxied, so each tab
///   gets its own `"browser-embed:<tab_key>"` listener.
/// - On macOS (`BROWSER_STORE_ID`) and Linux (`browser-embed-webview`), all embedded Browser
///   tabs share a single WebView data store whose proxy setting is store-wide; binding one
///   shared `"browser-embed"` listener prevents closing one tab from killing the proxy port
///   used by remaining open tabs (while `EMBED_DOMAIN` still isolates circuits per domain).
pub(crate) fn embed_proxy_scope_for_tab(tab_key: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        format!("browser-embed:{tab_key}")
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = tab_key;
        "browser-embed".to_string()
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn android_renderer_ready(app: AppHandle) -> Result<(), String> {
    crate::flush_boot_logs(&app);
    Ok(())
}

/// Authority-anchored rewrite of `https://api.kyc.rip/...` to its `.onion` hidden service
/// (`http://{KYC_API_ONION}/api{path}...`). Parses with `reqwest::Url::parse` and ONLY
/// rewrites when `scheme == "https"`, `host_str == Some("api.kyc.rip")`, `port.is_none()`,
/// and no credentials are present — so `https://api.kyc.rip.attacker.tld` and query strings
/// containing `https://api.kyc.rip` are never touched.
pub(crate) fn rewrite_kyc_api_to_onion(raw_url: &str) -> String {
    let Ok(u) = reqwest::Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    if u.scheme() != "https"
        || u.host_str() != Some("api.kyc.rip")
        || u.port().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return raw_url.to_string();
    }
    let path = u.path();
    let mut out = format!("http://{KYC_API_ONION}/api{path}");
    if let Some(q) = u.query() {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = u.fragment() {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Authority-anchored rewrite of `https://ros.rip/...` to `OTA_ONION_HOST`.
pub(crate) fn rewrite_ros_ota_to_onion(raw_url: &str) -> String {
    let Ok(u) = reqwest::Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    if u.scheme() != "https"
        || u.host_str() != Some("ros.rip")
        || u.port().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return raw_url.to_string();
    }
    let path = u.path();
    let mut out = format!("http://{}{path}", crate::updater::ota::OTA_ONION_HOST);
    if let Some(q) = u.query() {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = u.fragment() {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn validate_non_onion_host(url: &tauri::Url) -> Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL credentials are not allowed".into());
    }
    let raw_host = url.host_str().ok_or("URL has no host")?;
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
    {
        return Err("Local and private-network hosts are blocked".into());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_web_ip(ip) {
            return Err("Private/loopback IP destinations are blocked".into());
        }
    } else if raw_host.contains(':') || raw_host.contains('[') || raw_host.contains(']') {
        return Err("Malformed IPv6 host literal".into());
    }
    Ok(())
}

fn read_config_string(app: &AppHandle, key: &str) -> Option<String> {
    let dir = crate::paths::data_dir(app).ok()?;
    let path = dir.join("config.json");
    crate::paths::read_confined_to_string(&path)
        .ok()
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
        .and_then(|v| v.get(key).and_then(|m| m.as_str()).map(String::from))
}

fn target_matches_configured_origin(target: &tauri::Url, configured: &str) -> bool {
    let Ok(cfg) = tauri::Url::parse(configured.trim()) else {
        return false;
    };
    if cfg.scheme() != target.scheme() {
        return false;
    }
    match (target.host_str(), cfg.host_str()) {
        (Some(a), Some(b)) if !a.is_empty() && a.eq_ignore_ascii_case(b) => {}
        _ => return false,
    }
    target.port_or_known_default() == cfg.port_or_known_default()
}

fn custom_esplora_private_allowed(app: &AppHandle, target: &tauri::Url) -> bool {
    if !crate::wallet::scanner::read_config_bool(app, "esploraAllowPrivateNode") {
        return false;
    }
    let configured = match read_config_string(app, "esploraBackendUrl") {
        Some(u) if !u.trim().is_empty() => u,
        _ => return false,
    };
    target_matches_configured_origin(target, &configured)
}

fn is_tun_fake_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let b = a.octets();
            b[0] == 198 && (18..=19).contains(&b[1])
        }
        IpAddr::V6(_) => false,
    }
}

fn allowed_resolved_ip(bare_host: &str, ip: IpAddr) -> bool {
    if is_public_web_ip(ip) {
        return true;
    }
    // macOS/Linux/Windows TUN proxies (Clash/Surge/Mihomo) map public hostnames into
    // RFC 2544 Fake-IP space (198.18.0.0/15). Literal IP URLs are still rejected by validate_non_onion_host.
    bare_host.parse::<IpAddr>().is_err() && is_tun_fake_ip(ip)
}

fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("Too many redirects");
        }
        let u = attempt.url();
        if u.scheme() != "https" && u.scheme() != "http" {
            return attempt.error("Blocked redirect scheme");
        }
        if !is_onion(u.as_str()) {
            if let Ok(parsed) = tauri::Url::parse(u.as_str()) {
                if let Err(e) = validate_non_onion_host(&parsed) {
                    return attempt.error(e);
                }
            } else {
                return attempt.error("Invalid redirect URL");
            }
        }
        attempt.follow()
    })
}

/// True if the URL's host is a `.onion` (case-INSENSITIVE — an uppercase `.ONION`
/// must not slip past). A `.onion` is only reachable over Tor, so every egress path
/// forces such a target through Tor regardless of the configured routing mode;
/// otherwise it would DNS-leak to the system resolver / connect direct in clearnet
/// mode. Matches on the parsed host so a `.onion` string in a path/query can't
/// false-trigger; falls back to a lowercase substring scan for scheme-less inputs.
fn is_onion(url: &str) -> bool {
    match tauri::Url::parse(url) {
        Ok(u) => u
            .host_str()
            .map(|h| h.to_ascii_lowercase().ends_with(".onion"))
            .unwrap_or(false),
        Err(_) => url.to_ascii_lowercase().contains(".onion"),
    }
}

/// Fetch a URL through the CONFIGURED uplink (Tor / SOCKS / clearnet), returning the
/// body as a string. The renderer routes its external API calls (stats/price,
/// address ban-check, market validate, xmr.bio, …) through this so none of them
/// leak the user's IP via a direct clearnet `fetch()` while Tor is enabled.
#[tauri::command]
pub async fn proxied_get(app: AppHandle, url: String) -> Result<String, String> {
    let bytes = proxied_get_bytes(&app, &url, Duration::from_secs(15), None).await?;
    String::from_utf8(bytes).map_err(|e| format!("non-UTF-8 response: {e}"))
}

const AGENT_WEB_READ_MAX_BYTES: u64 = 1024 * 1024;
const AGENT_WEB_READ_MAX_REDIRECTS: usize = 5;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentWebReadResponse {
    status: u16,
    final_url: String,
    content_type: Option<String>,
    body: String,
}

fn is_public_web_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_multicast()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240)
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_web_ip(IpAddr::V4(v4));
            }
            let first = ip.segments()[0];
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (ip.segments()[0] == 0x2001 && ip.segments()[1] == 0x0db8))
        }
    }
}

fn validate_agent_web_url(raw: &str) -> Result<tauri::Url, String> {
    let url = tauri::Url::parse(raw).map_err(|_| "web_read requires a valid absolute URL")?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("web_read allows only http:// or https:// URLs".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("web_read does not allow URL credentials".into());
    }
    let host = url
        .host_str()
        .ok_or("web_read URL has no host")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
    {
        return Err("web_read blocks local and private-network hosts".into());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_web_ip(ip) {
            return Err("web_read blocks local and private-network addresses".into());
        }
    } else if !host.contains('.') {
        return Err("web_read requires a public hostname".into());
    }
    let port = url
        .port_or_known_default()
        .ok_or("web_read URL has no valid port")?;
    if port != 80 && port != 443 {
        return Err("web_read allows only standard web ports 80 and 443".into());
    }
    Ok(url)
}

/// Normalize a custom proxy address for `reqwest::Proxy::all`: bare `host:port` and
/// `socks5://host:port` become `socks5h://host:port` so DNS (including `.onion`) always
/// resolves remotely at the proxy without leaking locally.
pub(crate) fn normalize_socks5h_proxy(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("socks5://") {
        format!("socks5h://{rest}")
    } else if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("socks5h://{trimmed}")
    }
}

/// Resolve the effective transport route for a URL given the user's configured routing mode.
/// In `custom` mode (Whonix / external SOCKS5h), EVERY target — including `.onion` — goes
/// through the external SOCKS5h proxy, never embedded arti (avoids Tor-over-Tor).
pub(crate) fn resolve_fetch_route<'a>(mode: &'a str, target_url: &str) -> &'a str {
    if mode == "custom" {
        "custom"
    } else if is_onion(target_url) {
        "tor"
    } else {
        mode
    }
}

async fn agent_web_client(
    url: &tauri::Url,
    proxy: Option<&str>,
) -> Result<reqwest::Client, String> {
    let host = url.host_str().ok_or("web_read URL has no host")?;
    let port = url
        .port_or_known_default()
        .ok_or("web_read URL has no valid port")?;
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(20))
        .user_agent(concat!(
            "ripley-terminal-web-read/",
            env!("CARGO_PKG_VERSION")
        ));
    if let Some(proxy) = proxy {
        let normalized = normalize_socks5h_proxy(proxy);
        builder = builder.proxy(reqwest::Proxy::all(&normalized).map_err(|e| e.to_string())?);
    } else if host.parse::<IpAddr>().is_err() {
        let uri = url
            .as_str()
            .parse::<hyper::Uri>()
            .map_err(|_| "web_read URL could not be matched against the system proxy")?;
        let uses_system_proxy = hyper_util::client::proxy::matcher::Matcher::from_system()
            .intercept(&uri)
            .is_some();
        if !uses_system_proxy {
            // For a direct connection, resolve once, reject any private answer,
            // then pin the public address so DNS rebinding cannot swap in
            // loopback between validation and connect.
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
                .await
                .map_err(|e| format!("web_read DNS failed: {e}"))?
                .collect();
            if addresses.is_empty() {
                return Err("web_read DNS returned no addresses".into());
            }
            if addresses
                .iter()
                .any(|address| !is_public_web_ip(address.ip()))
            {
                return Err("web_read DNS resolved to a local or private-network address".into());
            }
            builder = builder.resolve(host, addresses[0]);
        }
        // With an OS proxy, the proxy resolves the public hostname. Do not
        // reject or pin the local resolver's address: fake-IP TUN proxies
        // deliberately return 198.18/15 tokens (e.g. Clash), while reqwest's
        // matching system-proxy transport sends the original hostname.
    }
    builder.build().map_err(|e| e.to_string())
}

async fn agent_web_read_reqwest(
    url: tauri::Url,
    proxy: Option<&str>,
) -> Result<AgentWebReadResponse, String> {
    let mut current = url;
    for redirects in 0..=AGENT_WEB_READ_MAX_REDIRECTS {
        let client = agent_web_client(&current, proxy).await?;
        let mut response = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if response.status().is_redirection() {
            if redirects == AGENT_WEB_READ_MAX_REDIRECTS {
                return Err("web_read exceeded its redirect limit".into());
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or("web_read redirect omitted Location")?;
            current = validate_agent_web_url(
                current
                    .join(location)
                    .map_err(|_| "web_read returned an invalid redirect")?
                    .as_str(),
            )?;
            continue;
        }
        if let Some(length) = response.content_length() {
            if length > AGENT_WEB_READ_MAX_BYTES {
                return Err(format!(
                    "web_read response is too large ({length} bytes; limit {AGENT_WEB_READ_MAX_BYTES})"
                ));
            }
        }
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            if bytes.len() as u64 + chunk.len() as u64 > AGENT_WEB_READ_MAX_BYTES {
                return Err(format!(
                    "web_read response exceeded its {AGENT_WEB_READ_MAX_BYTES} byte limit"
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(AgentWebReadResponse {
            status,
            final_url: current.to_string(),
            content_type,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    Err("web_read exceeded its redirect limit".into())
}

/// Read-only, size-capped public-web access for the shared model tool catalog.
/// The shell owns the GET-only boundary; the renderer supplies only a URL.
#[tauri::command]
pub async fn agent_web_read(app: AppHandle, url: String) -> Result<AgentWebReadResponse, String> {
    let parsed = validate_agent_web_url(&url)?;
    let mode = crate::wallet::scanner::read_routing_mode(&app);
    if mode == "tor" || (mode != "custom" && is_onion(parsed.as_str())) {
        let bytes = proxied_get_bytes(
            &app,
            parsed.as_str(),
            Duration::from_secs(20),
            Some(AGENT_WEB_READ_MAX_BYTES),
        )
        .await?;
        return Ok(AgentWebReadResponse {
            status: 200,
            final_url: parsed.to_string(),
            content_type: None,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    let proxy = if mode == "custom" {
        let value = crate::wallet::scanner::read_proxy_address(&app);
        if value.trim().is_empty() {
            return Err("Custom routing is selected but no proxy is configured.".into());
        }
        Some(value)
    } else {
        None
    };
    agent_web_read_reqwest(parsed, proxy.as_deref()).await
}

/// Binary-safe sibling of `proxied_get`: fetch a URL through the CONFIGURED uplink
/// (Tor / SOCKS / clearnet) and return the raw bytes. Used by the signed-OTA updater to
/// fetch the manifest, its detached `.sig` (64 raw bytes — would be mangled by the
/// UTF-8 path), and the `.tar.zst` archive. `timeout` lets a large archive download take
/// longer than the 15s API default; `max_bytes`, when set, aborts a clearnet response
/// whose declared Content-Length exceeds the cap (anti-DoS) and rejects any body that
/// still exceeds it after the read.
pub async fn proxied_get_bytes(
    app: &AppHandle,
    url: &str,
    timeout: Duration,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>, String> {
    let mode = crate::wallet::scanner::read_routing_mode(app);
    // Route first-party hosts through their onion when not on clearnet (no exit node, no
    // IP leak): api.kyc.rip, and ros.rip for OTA updates.
    let target = if mode != "clearnet" {
        rewrite_ros_ota_to_onion(&rewrite_kyc_api_to_onion(url))
    } else {
        url.to_string()
    };

    if !is_onion(&target) {
        let parsed = tauri::Url::parse(&target).map_err(|_| "Invalid URL".to_string())?;
        if parsed.scheme() != "https" && parsed.scheme() != "http" {
            return Err("Only http(s) URLs are supported".into());
        }
        validate_non_onion_host(&parsed)?;
    }

    // A .onion is only reachable over Tor — force it through Tor when not in custom
    // SOCKS5h mode (in custom/Whonix mode the external SOCKS5h proxy resolves .onion
    // remotely; forcing embedded arti would fail with Tor-over-Tor).
    let route = resolve_fetch_route(&mode, &target);
    // The cap is enforced DURING body collection on every route (Limited for Tor/SOCKS,
    // a chunk loop for clearnet), so an oversized/hostile response is aborted mid-stream
    // rather than fully buffered first.
    let cap_usize = max_bytes.map(|c| c.min(usize::MAX as u64) as usize);
    let bytes: Result<Vec<u8>, String> = match route {
        "tor" => match app.state::<crate::tor::TorState>().get_fetch_client().await {
            Some(tor) => match cap_usize {
                Some(l) => crate::tor::tor_get_capped(&tor, &target, l, timeout).await,
                None => crate::tor::tor_get(&tor, &target).await,
            },
            None => Err("Tor is not connected yet (required for this request)".into()),
        },
        "custom" => {
            let proxy = crate::wallet::scanner::read_proxy_address(app);
            if proxy.trim().is_empty() {
                Err("Custom routing selected but no proxy address is set".into())
            } else {
                match cap_usize {
                    Some(l) => crate::tor::socks_get_capped(&proxy, &target, l, timeout).await,
                    None => crate::tor::socks_get(&proxy, &target).await,
                }
            }
        }
        _ => {
            async {
                let parsed = tauri::Url::parse(&target).map_err(|_| "Invalid URL".to_string())?;
                let host = parsed.host_str().unwrap_or("");
                let bare_host = host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .trim_end_matches('.');
                let port = parsed.port_or_known_default().unwrap_or(443);
                let mut builder = reqwest::Client::builder().redirect(safe_redirect_policy());
                if bare_host.parse::<IpAddr>().is_err() {
                    let uses_system_proxy = target
                        .parse::<hyper::Uri>()
                        .ok()
                        .is_some_and(|uri| {
                            hyper_util::client::proxy::matcher::Matcher::from_system()
                                .intercept(&uri)
                                .is_some()
                        });
                    if !uses_system_proxy {
                        let addrs: Vec<SocketAddr> = tokio::time::timeout(
                            Duration::from_secs(5),
                            tokio::net::lookup_host((bare_host, port)),
                        )
                        .await
                        .map_err(|_| "DNS lookup timed out".to_string())?
                        .map_err(|e| format!("DNS lookup failed: {e}"))?
                        .collect();
                        if addrs.is_empty()
                            || addrs.iter().any(|a| !allowed_resolved_ip(bare_host, a.ip()))
                        {
                            return Err("Private/loopback destinations are blocked".into());
                        }
                        builder = builder.resolve_to_addrs(bare_host, &addrs);
                    }
                }
                let client = builder.build().map_err(|e| e.to_string())?;
                let resp = client
                    .get(&target)
                    .header(
                        "User-Agent",
                        concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")),
                    )
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                // Abort early if the server declares an over-cap size.
                if let (Some(cap), Some(len)) = (max_bytes, resp.content_length()) {
                    if len > cap {
                        return Err(format!("response too large: {len} > {cap} bytes"));
                    }
                }
                // Stream the body, enforcing the cap as it accumulates (a lying/absent
                // Content-Length can't sneak an over-cap body past us).
                let mut resp = resp;
                let mut buf: Vec<u8> = Vec::new();
                while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                    if let Some(cap) = max_bytes {
                        if buf.len() as u64 + chunk.len() as u64 > cap {
                            return Err(format!("response too large (> {cap} bytes)"));
                        }
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(buf)
            }
            .await
        }
    };
    bytes
}

#[derive(serde::Deserialize)]
pub struct RosFetchReq {
    pub url: String,
    pub method: Option<String>,
    pub headers: Option<std::collections::HashMap<String, String>>,
    pub body: Option<String>,
    #[serde(default, rename = "bodyBase64")]
    pub body_base64: Option<String>,
}

pub(crate) fn decode_fetch_body(req: &RosFetchReq) -> Result<Vec<u8>, String> {
    let bytes = match req.body_base64.as_deref() {
        Some(b64) if !b64.is_empty() => base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|_| "Invalid bodyBase64".to_string())?,
        _ => req.body.clone().unwrap_or_default().into_bytes(),
    };
    if bytes.len() > FETCH_MAX_REQUEST {
        return Err("Request body exceeds size limit".into());
    }
    Ok(bytes)
}

/// Shared routing for BOTH fetch commands: resolves the uplink (isolated Tor / custom SOCKS / clearnet),
/// applies the authority-anchored api.kyc.rip → .onion rewrite, enforces SSRF / redirect / size guards,
/// and returns `(status, lowercase_headers, raw_bytes)`.
async fn route_fetch(
    app: &AppHandle,
    req: &RosFetchReq,
    binary_stream: bool,
) -> Result<(u16, std::collections::HashMap<String, String>, Vec<u8>), String> {
    let app = app.clone();
    let mode = crate::wallet::scanner::read_routing_mode(&app);
    let method = req.method.as_deref().unwrap_or("GET").to_ascii_uppercase();
    let body = decode_fetch_body(req)?;
    let has_body = !body.is_empty();
    let target = if mode != "clearnet" {
        rewrite_kyc_api_to_onion(&req.url)
    } else {
        req.url.clone()
    };

    let parsed = tauri::Url::parse(&target).map_err(|_| "Invalid URL".to_string())?;
    let onion = is_onion(&target);
    let esplora_private = !onion && custom_esplora_private_allowed(&app, &parsed);
    if !onion {
        if parsed.scheme() != "https" && parsed.scheme() != "http" {
            return Err("Only http(s) URLs are supported".into());
        }
        if esplora_private {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err("URL credentials are not allowed".into());
            }
        } else {
            validate_non_onion_host(&parsed)?;
        }
    }

    // A .onion is only reachable over Tor — in clearnet/tor mode route via embedded
    // arti (using the dedicated fetch-isolated TorClient), while in custom mode route
    // via the user's SOCKS5h proxy (no Tor-over-Tor).
    let route = resolve_fetch_route(&mode, &target);
    let header_pairs: Vec<(String, String)> = req
        .headers
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let req_timeout = if binary_stream {
        Duration::from_secs(180)
    } else {
        Duration::from_secs(60)
    };
    let reqwest_timeout = if binary_stream {
        Duration::from_secs(180)
    } else {
        Duration::from_secs(30)
    };

    match route {
        "tor" => match app.state::<crate::tor::TorState>().get_fetch_client().await {
            Some(tor) => {
                // Multi-MB binary downloads (`unkernel.wasm`, `toolbox.erofs.*`) derive their own
                // isolated circuit so parallel chunk downloads don't bottleneck one exit circuit.
                let client = if binary_stream {
                    tor.isolated_client()
                } else {
                    tor
                };
                let m =
                    hyper::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
                crate::tor::tor_request_full_with_timeout(
                    &client,
                    m,
                    &target,
                    body,
                    &header_pairs,
                    Some(FETCH_MAX_RESPONSE),
                    req_timeout,
                )
                .await
            }
            None => Err("Tor is enabled but not connected yet".into()),
        },
        "custom" => {
            let proxy = crate::wallet::scanner::read_proxy_address(&app);
            if proxy.trim().is_empty() {
                Err("Custom routing selected but no proxy address is set".into())
            } else {
                // Normalize bare host:port → socks5h://host:port so .onion & DNS resolve remotely.
                let normalized = normalize_socks5h_proxy(&proxy);
                let px = reqwest::Proxy::all(&normalized).map_err(|e| e.to_string())?;
                ros_reqwest(
                    reqwest::Client::builder().proxy(px),
                    &method,
                    &target,
                    &req.headers,
                    &body,
                    has_body,
                    reqwest_timeout,
                )
                .await
            }
        }
        _ => {
            if esplora_private {
                return ros_reqwest(
                    reqwest::Client::builder(),
                    &method,
                    &target,
                    &req.headers,
                    &body,
                    has_body,
                    reqwest_timeout,
                )
                .await;
            }
            let host = parsed.host_str().unwrap_or("");
            let bare_host = host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim_end_matches('.');
            let port = parsed.port_or_known_default().unwrap_or(443);
            let mut builder = reqwest::Client::builder();
            if bare_host.parse::<IpAddr>().is_err() {
                let uses_system_proxy = target
                    .parse::<hyper::Uri>()
                    .ok()
                    .is_some_and(|uri| {
                        hyper_util::client::proxy::matcher::Matcher::from_system()
                            .intercept(&uri)
                            .is_some()
                    });
                if !uses_system_proxy {
                    let addrs: Vec<SocketAddr> = tokio::time::timeout(
                        Duration::from_secs(5),
                        tokio::net::lookup_host((bare_host, port)),
                    )
                    .await
                    .map_err(|_| "DNS lookup timed out".to_string())?
                    .map_err(|e| format!("DNS lookup failed: {e}"))?
                    .collect();
                    if addrs.is_empty()
                        || addrs.iter().any(|a| !allowed_resolved_ip(bare_host, a.ip()))
                    {
                        return Err("Private/loopback destinations are blocked".into());
                    }
                    builder = builder.resolve_to_addrs(bare_host, &addrs);
                }
            }
            ros_reqwest(
                builder,
                &method,
                &target,
                &req.headers,
                &body,
                has_body,
                reqwest_timeout,
            )
            .await
        }
    }
}

/// General HTTP behind a hosted RipleyOS renderer (window.__rosNative.fetch).
/// Returns `{ ok, status, headers, body }` across Tor, custom SOCKS5h, and clearnet.
#[tauri::command]
pub async fn ros_native_fetch(app: AppHandle, req: RosFetchReq) -> Result<Value, String> {
    match route_fetch(&app, &req, false).await {
        Ok((status, headers, bytes)) => Ok(json!({
            "ok": status < 400,
            "status": status,
            "headers": headers,
            "body": String::from_utf8_lossy(&bytes),
        })),
        Err(e) => Ok(json!({
            "ok": false,
            "status": 502,
            "headers": std::collections::HashMap::<String, String>::new(),
            "body": e,
        })),
    }
}

/// Same routing, BINARY-safe. Returns the response body as raw bytes over IPC
/// (`tauri::ipc::Response`) — no base64, no UTF-8 conversion, so images/archives survive intact.
#[tauri::command]
pub async fn ros_native_fetch_bytes(
    app: AppHandle,
    req: RosFetchReq,
) -> Result<tauri::ipc::Response, String> {
    let (status, _headers, bytes) = route_fetch(&app, &req, true).await?;
    if status >= 400 {
        return Err(format!("upstream {status}"));
    }
    Ok(tauri::ipc::Response::new(bytes))
}

/// Shared reqwest send (clearnet + custom-SOCKS): full method/headers/body → (status, headers, body).
async fn ros_reqwest(
    builder: reqwest::ClientBuilder,
    method: &str,
    url: &str,
    headers: &Option<std::collections::HashMap<String, String>>,
    body: &[u8],
    has_body: bool,
    timeout: Duration,
) -> Result<(u16, std::collections::HashMap<String, String>, Vec<u8>), String> {
    let client = builder
        .timeout(timeout)
        .redirect(safe_redirect_policy())
        .build()
        .map_err(|e| e.to_string())?;
    let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut rb = client.request(m, url).header(
        "User-Agent",
        concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")),
    );
    if let Some(hs) = headers {
        for (k, v) in hs {
            if [
                "host",
                "content-length",
                "connection",
                "transfer-encoding",
                "upgrade",
            ]
            .iter()
            .any(|b| k.eq_ignore_ascii_case(b))
            {
                continue;
            }
            rb = rb.header(k, v);
        }
    }
    if has_body {
        rb = rb.body(body.to_vec());
    }
    let mut resp = rb.send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let mut resp_headers = std::collections::HashMap::new();
    for (name, val) in resp.headers() {
        if let Ok(v) = val.to_str() {
            let key = name.as_str().to_ascii_lowercase();
            resp_headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(v);
                })
                .or_insert_with(|| v.to_string());
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if out.len() + chunk.len() > FETCH_MAX_RESPONSE {
            return Err("Response exceeds fetch size limit".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok((status, resp_headers, out))
}

/// Open a real native browser window at `url`. The ROS Browser app uses this when
/// hosted so ANY site renders — no X-Frame-Options / iframe limits (an iframe can't
/// show google.com etc.).
///
/// Egress follows the user's routing `mode` (same switch as the rest of the shell):
/// "tor" → our loopback arti SOCKS proxy (Tor); "custom" → the user's proxy;
/// anything else → clearnet/direct. The user decides the mode — but we REFUSE to
/// open (rather than silently go direct) when Tor mode is selected yet Tor isn't
/// ready, or when the target is a .onion outside Tor mode (see resolve_browser_proxy).
///
/// The webview proxy is fixed at CREATE time (can't be changed later), so we close
/// any prior browser window and open a fresh one each time — that guarantees the
/// current routing mode is applied (a reused window would keep its old proxy).
static BROWSER_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[tauri::command]
pub async fn open_native_browser(
    app: AppHandle,
    url: String,
    mode: Option<String>,
    proxy: Option<String>,
) -> Result<(), String> {
    let parsed: tauri::Url = url.parse().map_err(|e| format!("invalid url: {e}"))?;
    let effective_mode =
        Some(mode.unwrap_or_else(|| crate::wallet::scanner::read_routing_mode(&app)));
    let effective_proxy =
        proxy.or_else(|| Some(crate::wallet::scanner::read_proxy_address(&app)));
    crate::tor::set_browser_win_domain(parsed.host_str());
    let proxy_url = resolve_scoped_browser_proxy(
        &app,
        &parsed,
        &effective_mode,
        &effective_proxy,
        "browser-win",
    )?;
    // Surface what routing the browser actually got — so "not using Tor" is diagnosable.
    let via = proxy_url
        .as_ref()
        .map(|u| u.to_string())
        .unwrap_or_else(|| "direct".into());
    crate::emit_log(
        &app,
        "BROWSER",
        "info",
        &format!(
            "open {} · mode={} · via {}",
            parsed.host_str().unwrap_or("?"),
            effective_mode.as_deref().unwrap_or("?"),
            via
        ),
    );

    // Close any previous browser window so the fresh one takes the current proxy.
    for (label, win) in app.webview_windows() {
        if label.starts_with("ros-browser") {
            let _ = win.destroy();
        }
    }
    let seq = BROWSER_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let label = format!("ros-browser-{seq}");
    let mut b = tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::External(parsed))
        .title("RipleyOS Browser")
        .inner_size(1100.0, 780.0);
    #[cfg(target_os = "macos")]
    {
        if crate::paths::is_portable() {
            b = b.incognito(true);
        } else if macos_has_custom_datastore() {
            b = b.data_store_identifier(BROWSER_STORE_ID);
        }
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(dir) = crate::paths::webview_dir("browser-win") {
        crate::paths::audit_confined_tree(&dir)?;
        b = b.data_directory(dir);
    }
    let has_proxy = proxy_url.is_some();
    if let Some(pu) = proxy_url {
        b = b.proxy_url(pu);
    }
    #[cfg(target_os = "macos")]
    reset_macos_datastore_proxy_if_direct(&app, BROWSER_STORE_ID, has_proxy).await;
    b.build().map_err(|e| e.to_string())?;
    Ok(())
}

/// Validate a URL before handing it to the OS (B2, 2026-11-15): http(s) only, no embedded
/// credentials, no control characters, bounded length. The parsed value is what gets opened —
/// never the raw string.
fn validate_external_url(url: &str) -> Result<tauri::Url, String> {
    if url.is_empty() || url.len() > 2048 {
        return Err("refusing empty or oversized url".into());
    }
    if url.chars().any(|c| c.is_control()) {
        return Err("refusing url with control characters".into());
    }
    let parsed: tauri::Url = url.parse().map_err(|e| format!("invalid url: {e}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("refusing non-http(s) url ({scheme})"));
    }
    // Reject credentials-in-URL openers (rare phishing vector for OS handlers).
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("refusing url with embedded credentials".into());
    }
    Ok(parsed)
}

/// Open a URL in the OS default browser / handler (not the in-app ROS browser).
/// Used for deep-links that need a real client — Telegram (t.me), mailto, etc.
///
/// B2 (2026-11-15): this used to run `cmd /C start "" <url>` on Windows. `cmd.exe` re-parses its
/// arguments, so an `&`/`^`/`%` in a URL was a command separator — an injection reachable from a
/// compromised page in the app. Now the `open` crate talks to the platform API directly
/// (ShellExecuteW / `open` / `xdg-open`) with the URL as one literal argument: no shell anywhere.
#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let parsed = validate_external_url(&url)?;
    open::that(parsed.as_str()).map_err(|e| format!("Failed to open external url: {e}"))
}

#[cfg(test)]
mod external_url_tests {
    use super::validate_external_url;

    #[test]
    fn accepts_plain_http_and_percent_encoded_metacharacters() {
        for url in [
            "https://example.com/",
            "http://example.com/a?b=1&c=2",
            "https://example.com/?q=%22%26calc.exe%22",
            "https://example.com/path%20with%20space",
            // shell metacharacters are just data now: the parser percent-encodes them and `open`
            // receives one literal argument (there is no shell in the path any more)
            "https://example.com/?q=\"&calc\"",
            "https://example.com/<script>|^%",
        ] {
            assert!(validate_external_url(url).is_ok(), "{url} should be accepted");
        }
    }

    #[test]
    fn refuses_other_schemes_credentials_controls_and_shell_metacharacters() {
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "cmd:calc",
            "mailto:x@example.com",
            "https://user:pass@example.com/",
            "https://example.com/\nnext",
        ] {
            assert!(validate_external_url(url).is_err(), "{url} should be refused");
        }
    }
}

// ---- Embedded browser (child webview positioned over the ROS Browser frame) ----
// Unlike open_native_browser (a separate window), this is a child webview of the
// main window, positioned by the ROS Browser app over its content frame in logical
// px. Native child webviews always float above HTML, so the ROS side hides it when
// the Browser window isn't the topmost (covered / behind another window / minimized).
const EMBED_LABEL: &str = "ros-embed";
const MAX_EMBED_TABS: usize = 6;

#[derive(Clone, Debug)]
struct EmbedTabRecord {
    label: String,
    mode: String,
    url: String,
    seq: u64,
    ext_channel: String,
    ext_secret: String,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct EmbedExtMenuItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub contexts: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct EmbedExtConfig {
    enabled: bool,
    manifest_json: String,
    ext_base_url: String,
    x_main_script: String,
    isolated_script: String,
    content_css: String,
    context_menus: Vec<EmbedExtMenuItem>,
}

const EXT_SCRIPT_MAX_BYTES: usize = 2 * 1024 * 1024;
const EXT_SEND_MAX_BYTES: usize = 12 * 1024 * 1024;
const EXT_CHUNK_MAX_PARTS: usize = 128;
const EXT_CHUNK_MAX_BYTES: usize = 16 * 1024;

static EMBED_EXT_CONFIG: std::sync::LazyLock<std::sync::Mutex<EmbedExtConfig>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(EmbedExtConfig::default()));

static EMBED_EXT_CHUNKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, Vec<Option<String>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

pub(crate) fn reassemble_ext_chunk(
    tab_key: &str,
    msg_id: &str,
    idx: usize,
    total: usize,
    data: String,
) -> Option<String> {
    if total == 0 || total > EXT_CHUNK_MAX_PARTS || idx >= total || data.len() > EXT_CHUNK_MAX_BYTES {
        return None;
    }
    let key = format!("{tab_key}:{msg_id}");
    let mut map = EMBED_EXT_CHUNKS.lock().ok()?;
    if map.len() > 64 && !map.contains_key(&key) {
        map.clear();
    }
    let slots = map.entry(key.clone()).or_insert_with(|| vec![None; total]);
    if slots.len() != total {
        map.remove(&key);
        return None;
    }
    slots[idx] = Some(data);
    if slots.iter().all(Option::is_some) {
        let taken = map.remove(&key)?;
        let mut out = String::new();
        for part in taken.into_iter().flatten() {
            out.push_str(&part);
        }
        if out.len() <= EXT_SEND_MAX_BYTES {
            return Some(out);
        }
    }
    None
}

static EMBED_TABS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, EmbedTabRecord>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static EMBED_ACTIVE_KEY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static EMBED_TAB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn sanitize_embed_tab_key(tab_id: Option<&str>) -> String {
    match tab_id.map(str::trim).filter(|s| !s.is_empty() && *s != "default") {
        Some(raw) => {
            let clean: String = raw
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .take(32)
                .collect();
            if clean.is_empty() {
                "default".to_string()
            } else {
                clean
            }
        }
        None => "default".to_string(),
    }
}

pub(crate) fn embed_label_for_tab(tab_key: &str) -> String {
    if tab_key == "default" {
        EMBED_LABEL.to_string()
    } else {
        format!("{EMBED_LABEL}-{tab_key}")
    }
}

fn resolve_active_or_given_tab_key(tab_id: Option<&str>) -> String {
    if tab_id.map(str::trim).is_some_and(|s| !s.is_empty()) {
        return sanitize_embed_tab_key(tab_id);
    }
    EMBED_ACTIVE_KEY
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| "default".to_string())
}

/// The routing mode the current embed webview was CREATED under. Its proxy is fixed
/// at creation, so if the user later switches routing (e.g. clearnet → Tor) the embed
/// keeps its original transport. We refuse to navigate a stale-mode embed rather than
/// leak (a clearnet-created embed would load over clearnet while the UI shows Tor).
/// Set on open, cleared on close. std Mutex is fine — never held across an await.
static EMBED_MODE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// Last URL we asked/observed the embedded browser to load. We keep this ourselves
/// because `Webview::url()` can panic inside wry/WKWebView when WebKit reports a nil
/// URL during early/rapid child-webview navigation.
static EMBED_URL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Resolve the webview proxy for the user's routing mode (shared by both browsers).
///
/// The webview's proxy is fixed at CREATE time and can't be changed afterwards, so a
/// wrong choice here is a silent leak for the window's whole lifetime. Two safety
/// rules the webview can't enforce itself — both return an actionable Err so the
/// caller surfaces the problem instead of opening a leaky window:
///   1. Tor mode but the SOCKS port is 0 (Tor still bootstrapping / just restarted)
///      → REFUSE. Building the webview with no proxy would load over CLEARNET while
///      the user believes they're on Tor (IP leak).
///   2. A `.onion` target with anything other than a live Tor proxy → REFUSE. An
///      onion can't resolve without Tor; a direct/custom webview would DNS-leak the
///      onion address instead of failing cleanly.
/// Ok(None) means an intentional direct clearnet connection.
/// Normalize a custom proxy string into a `tauri::Url` accepted by `wry` (`socks5://host:port`
/// or `http://host:port`). Maps `socks5h://` and `socks://` to `socks5://` because
/// `tauri-runtime-wry::parse_proxy_url` accepts only `socks5` and `http` schemes.
pub(crate) fn normalize_webview_proxy_url(raw_input: &str) -> Option<tauri::Url> {
    let raw = crate::wallet::scanner::fold_fullwidth(raw_input.trim());
    if raw.is_empty() {
        return None;
    }
    let with_scheme = if let Some(rest) = raw.strip_prefix("socks5h://") {
        format!("socks5://{rest}")
    } else if let Some(rest) = raw.strip_prefix("socks://") {
        format!("socks5://{rest}")
    } else if raw.contains("://") {
        raw
    } else {
        format!("socks5://{raw}")
    };
    let parsed: tauri::Url = with_scheme.parse().ok()?;
    if !matches!(parsed.scheme(), "socks5" | "http") {
        return None;
    }
    if parsed.host_str().is_none() || parsed.port().is_none() {
        return None;
    }
    Some(parsed)
}

pub(crate) fn resolve_browser_proxy(
    url: &tauri::Url,
    mode: &Option<String>,
    proxy: &Option<String>,
) -> Result<Option<tauri::Url>, String> {
    let onion = url
        .host_str()
        .map(|h| h.to_ascii_lowercase().ends_with(".onion"))
        .unwrap_or(false);
    match mode.as_deref() {
        Some("tor") => {
            let p = crate::tor::socks_port();
            if p == 0 {
                return Err("Tor is still connecting — try again in a moment.".into());
            }
            Ok(format!("socks5://127.0.0.1:{p}").parse().ok())
        }
        Some("custom") => {
            let raw = crate::wallet::scanner::fold_fullwidth(proxy.as_deref().unwrap_or("").trim());
            if raw.is_empty() {
                return Err("Custom routing is selected but no SOCKS proxy is configured.".into());
            }
            let Some(parsed) = normalize_webview_proxy_url(&raw) else {
                return Err(format!(
                    "Invalid proxy address \"{raw}\" — expected host:port (e.g. 127.0.0.1:9050)."
                ));
            };
            if onion && parsed.scheme() != "socks5" {
                return Err(
                    "Opening a .onion address in Custom mode requires a SOCKS5 proxy.".into(),
                );
            }
            Ok(Some(parsed))
        }
        // Any non-Tor / non-SOCKS5-custom mode can't reach an onion — refuse rather than leak it.
        _ if onion => Err("This is a .onion address — switch routing to Tor to open it.".into()),
        Some("clearnet") | None => Ok(None),
        Some(other) => Err(format!(
            "Unknown routing mode {other:?}; refusing to open a direct browser connection."
        )),
    }
}

/// Resolve the proxy URL for a named WebView surface (`"browser-embed"`, `"browser-win"`, etc.),
/// binding an isolated ephemeral loopback SOCKS5 listener when `mode == Some("tor")`.
pub(crate) fn resolve_scoped_browser_proxy(
    app: &AppHandle,
    url: &tauri::Url,
    mode: &Option<String>,
    proxy: &Option<String>,
    scope: &str,
) -> Result<Option<tauri::Url>, String> {
    let base = resolve_browser_proxy(url, mode, proxy)?;
    if mode.as_deref() == Some("tor") {
        let port = app
            .state::<crate::tor::TorState>()
            .ensure_webview_proxy(scope)?;
        return Ok(format!("socks5://127.0.0.1:{port}").parse().ok());
    }
    Ok(base)
}

/// Pre-open gate for spawning a NEW Browser tab or window (whose fresh WebView will be
/// created under the current routing config). Enforces Tor-ready and `.onion` fail-closed
/// invariants without rejecting when the opener tab was created before a routing-mode switch.
fn guard_new_browser_tab_target(app: &AppHandle, url: &tauri::Url) -> Result<(), String> {
    let mode = crate::wallet::scanner::read_routing_mode(app);
    let tor_ready = crate::tor::socks_port() != 0;
    if mode == "tor" && !tor_ready {
        return Err("Tor is still connecting — try again in a moment.".into());
    }
    let custom_socks_ready = mode == "custom" && {
        let raw = crate::wallet::scanner::read_proxy_address(app);
        normalize_webview_proxy_url(&raw).is_some_and(|u| u.scheme() == "socks5")
    };
    let onion = url
        .host_str()
        .map(|h| h.to_ascii_lowercase().ends_with(".onion"))
        .unwrap_or(false);
    if onion && !((mode == "tor" && tor_ready) || custom_socks_ready) {
        return Err("This is a .onion address — switch routing to Tor to open it.".into());
    }
    Ok(())
}

fn emit_embed_new_tab(app: &AppHandle, tab_key: &str, url: &tauri::Url) {
    if is_self_app_link(url) {
        crate::emit_log(app, "DEEP_LINK", "info", url.as_str());
        return;
    }
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return;
    }
    match guard_new_browser_tab_target(app, url) {
        Ok(()) => {
            let msg = if tab_key == "default" {
                url.to_string()
            } else {
                format!("@{tab_key}|{url}")
            };
            crate::emit_log(app, "BROWSER_NEW_TAB", "info", &msg);
        }
        Err(reason) => {
            crate::emit_log(app, "BROWSER", "warn", &reason);
        }
    }
}

fn emit_embed_new_win(app: &AppHandle, url: &tauri::Url) {
    if is_self_app_link(url) {
        crate::emit_log(app, "DEEP_LINK", "info", url.as_str());
        return;
    }
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return;
    }
    match guard_new_browser_tab_target(app, url) {
        Ok(()) => {
            crate::emit_log(app, "BROWSER_NEW_WIN", "info", url.as_str());
        }
        Err(reason) => {
            crate::emit_log(app, "BROWSER", "warn", &reason);
        }
    }
}

/// Pre-navigation gate for the case where we reuse an EXISTING webview (whose proxy
/// is already fixed) and only have the target URL + the current routing config —
/// mirrors `resolve_browser_proxy`'s rules so an embed can't be pointed at a leaky
/// target while Tor is down or at an onion outside Tor/Custom-SOCKS5 mode.
fn guard_browser_target_for_tab(
    app: &AppHandle,
    tab_key: &str,
    url: &tauri::Url,
) -> Result<(), String> {
    guard_new_browser_tab_target(app, url)?;
    let mode = crate::wallet::scanner::read_routing_mode(app);
    let created_opt = EMBED_TABS
        .lock()
        .ok()
        .and_then(|m| m.get(tab_key).map(|r| r.mode.clone()))
        .or_else(|| EMBED_MODE.lock().ok().and_then(|g| g.clone()));
    if let Some(created) = created_opt {
        if created != mode {
            return Err(
                "Routing mode changed since this page was opened — reopen the browser to apply it."
                    .into(),
            );
        }
    }
    Ok(())
}

fn guard_browser_target(app: &AppHandle, url: &tauri::Url) -> Result<(), String> {
    let key = resolve_active_or_given_tab_key(None);
    guard_browser_target_for_tab(app, &key, url)
}

/// Parse "r,g,b" (from the ROS theme's computed bg) into a webview background color,
/// so the embed matches the theme instead of flashing white before the page paints.
pub(crate) fn parse_rgb(s: &str) -> Option<tauri::webview::Color> {
    let p: Vec<u8> = s.split(',').filter_map(|v| v.trim().parse().ok()).collect();
    if p.len() >= 3 {
        Some(tauri::webview::Color(p[0], p[1], p[2], 255))
    } else {
        None
    }
}

/// Pin the embed's zoom to `z` (the OS text-scale factor from ROS; 1.0 = 100%).
/// macOS WKWebView has TWO zooms and tauri only exposes one: `pageZoom` (layout —
/// what set_zoom drives) and `magnification` (visual scale, NO reflow — content
/// draws bigger and clips at the right/bottom edge, exactly the "oversized page"
/// symptom). Child webviews have come up scaled on HiDPI, so go straight to the
/// WKWebView: read both, log anything off (evidence in the core log), then pin
/// magnification=1 and pageZoom=z.
#[cfg(target_os = "macos")]
pub(crate) fn embed_pin_zoom(app: &AppHandle, wv: &tauri::Webview, z: f64) {
    let app2 = app.clone();
    let _ = wv.with_webview(move |pw| {
        let view = unsafe { &*(pw.inner() as *const objc2_web_kit::WKWebView) };
        let (mag, pz) = unsafe { (view.magnification(), view.pageZoom()) };
        // Touch the view ONLY when a value is actually off-target: re-setting zoom on an
        // already-correct, live page is a needless repaint (and the blank-page suspect).
        if (mag - 1.0).abs() > 0.001 || (pz - z).abs() > 0.001 {
            crate::emit_log(
                &app2,
                "BROWSER",
                "info",
                &format!("embed zoom pin: magnification {mag:.2}→1.00 · pageZoom {pz:.2}→{z:.2}"),
            );
            unsafe {
                view.setMagnification(1.0);
                view.setPageZoom(z);
            }
        }
    });
}
#[cfg(not(target_os = "macos"))]
pub(crate) fn embed_pin_zoom(_app: &AppHandle, wv: &tauri::Webview, z: f64) {
    let _ = wv.set_zoom(z);
}

/// Where a link clicked inside the embedded browser goes. Ripley's own links must reach
/// the OS router — never load as a page inside the sandboxed embed (that would render a
/// second copy of the OS in a browsed page, or dead-end on a scheme the webview can't render).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EmbedNav {
    /// A normal page: load it in the embed.
    Load,
    /// Cancel, and hand the URL to ROS on this core-log source. `DEEP_LINK` = the OS
    /// deep-link path (`https://app.ros.rip/…` App Links → open the app/route);
    /// `BROWSER_URI` = the Browser's URI router (wallet URIs; it has the opener page
    /// that the SIWR sign-in site check needs).
    Forward(&'static str),
    /// Cancel and log: Ripley's local schemes would run with local-context power.
    Refuse,
}

/// `https?://app.ros.rip/…` — RipleyOS's own App-Link origin.
pub(crate) fn is_self_app_link(url: &tauri::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url
            .host_str()
            .is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case("app.ros.rip"))
}

/// The embed's navigation rule. `app.ros.rip` is RipleyOS's own App-Link origin, so a
/// link to it is an OS navigation (open an app / a SOLO route), not a page. Wallet and
/// deep-link schemes (`monero:`, `xmr402:`, `ripley:`, `monero-signin:` …) can't render
/// in a webview either, so they go to the Browser's URI router too.
pub(crate) fn embed_navigation_route(url: &tauri::Url) -> EmbedNav {
    match url.scheme() {
        "ros" | "tauri" | "ipc" | "asset" | "file" | "ripley-embed-sig" => EmbedNav::Refuse,
        "http" | "https" if is_self_app_link(url) => EmbedNav::Forward("DEEP_LINK"),
        "monero" | "bitcoin" | "lightning" | "solana" | "ethereum" | "xmr402" | "ripley"
        | "monero-signin" => EmbedNav::Forward("BROWSER_URI"),
        _ => EmbedNav::Load,
    }
}

fn percent_decode_sig(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse a synchronous `ripley-embed-sig:<nonce>:<KIND>:<percent-encoded-payload>` navigation
/// emitted by the main-frame init script (`on_navigation` intercepts and cancels it immediately,
/// avoiding `document.title` KVO coalescing and background timer throttling).
pub(crate) fn parse_embed_nav_signal(url: &tauri::Url, nonce: &str) -> Option<EmbedTitleSignal> {
    if !url.scheme().eq_ignore_ascii_case("ripley-embed-sig") || nonce.is_empty() {
        return None;
    }
    let rest = url.as_str().split_once(':')?.1;
    let (given, after_nonce) = rest.split_once(':')?;
    if given != nonce {
        return None;
    }
    let (kind, encoded) = after_nonce.split_once(':')?;
    if !matches!(kind, "RCTX" | "RNEWTAB" | "RNEWWIN" | "RKEY" | "RURI") {
        return None;
    }
    let decoded = percent_decode_sig(encoded)?;
    let synth = format!("\u{2063}{kind}:{nonce}:{decoded}");
    match parse_embed_title_signal(&synth, nonce) {
        EmbedTitleSignal::Ignore | EmbedTitleSignal::Title(_) => None,
        sig => Some(sig),
    }
}

/// Route `target="_blank"` / `window.open` requests inside `ros-embed`.
/// Never spawns an unproxied native popup window: App Links forward to `DEEP_LINK`,
/// valid `http(s)` URLs open a new Browser tab (`BROWSER_NEW_TAB`), and everything else
/// (including scripted payment URIs without a direct user click) is refused.
pub(crate) fn embed_new_window_route(url: &tauri::Url) -> Option<&'static str> {
    if is_self_app_link(url) {
        return Some("DEEP_LINK");
    }
    if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() {
        return Some("BROWSER_NEW_TAB");
    }
    None
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
struct EmbedContextHit {
    #[serde(default)]
    tab_key: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    sel: String,
    #[serde(default)]
    edit: bool,
}

static EMBED_CTX_HIT: std::sync::Mutex<Option<EmbedContextHit>> = std::sync::Mutex::new(None);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EmbedTitleSignal {
    ContextMenu(String),
    NewTab(String),
    NewWin(String),
    Shortcut(String),
    Uri(String),
    Ext(String),
    ExtChunk {
        id: String,
        idx: usize,
        total: usize,
        data: String,
    },
    Spa { url: String, title: String },
    Title(String),
    Ignore,
}

pub(crate) fn parse_embed_title_signal(raw: &str, nonce: &str) -> EmbedTitleSignal {
    if let Some(rest) = raw.strip_prefix("\u{2063}RCTX:") {
        if let Some((given, payload)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce && payload.len() <= 8192 {
                return EmbedTitleSignal::ContextMenu(payload.to_string());
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if let Some(rest) = raw.strip_prefix("\u{2063}RNEWTAB:") {
        if let Some((given, target)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce && target.len() <= 4096 {
                return EmbedTitleSignal::NewTab(target.to_string());
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if let Some(rest) = raw.strip_prefix("\u{2063}RNEWWIN:") {
        if let Some((given, target)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce && target.len() <= 4096 {
                return EmbedTitleSignal::NewWin(target.to_string());
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if let Some(rest) = raw.strip_prefix("\u{2063}RKEY:") {
        if let Some((given, cmd)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce && !cmd.is_empty() && cmd.len() <= 64 {
                return EmbedTitleSignal::Shortcut(cmd.to_string());
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if let Some(rest) = raw.strip_prefix("\u{2063}RURI:") {
        if let Some((given, target)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce && target.len() <= 8192 {
                if let Ok(u) = tauri::Url::parse(target.trim()) {
                    if matches!(
                        u.scheme(),
                        "monero" | "bitcoin" | "lightning" | "solana" | "ethereum" | "xmr402" | "ripley" | "monero-signin"
                    ) {
                        return EmbedTitleSignal::Uri(u.to_string());
                    }
                }
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if let Some(rest) = raw.strip_prefix("\u{2063}REXT:") {
        if let Some((given, payload)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce && payload.len() <= 32768 {
                return EmbedTitleSignal::Ext(payload.to_string());
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if let Some(rest) = raw.strip_prefix("\u{2063}REXTC:") {
        if let Some((given, after_nonce)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce {
                if let Some((msg_id, after_id)) = after_nonce.split_once(':') {
                    if !msg_id.is_empty() && msg_id.len() <= 32 {
                        if let Some((counts, data)) = after_id.split_once(':') {
                            if let Some((idx_s, tot_s)) = counts.split_once('/') {
                                if let (Ok(idx), Ok(total)) = (idx_s.parse::<usize>(), tot_s.parse::<usize>()) {
                                    if total > 0 && total <= EXT_CHUNK_MAX_PARTS && idx < total && data.len() <= EXT_CHUNK_MAX_BYTES {
                                        return EmbedTitleSignal::ExtChunk {
                                            id: msg_id.to_string(),
                                            idx,
                                            total,
                                            data: data.to_string(),
                                        };
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if let Some(rest) = raw.strip_prefix("\u{2063}RSPA:") {
        if let Some((given, payload)) = rest.split_once(':') {
            if !nonce.is_empty() && given == nonce && payload.len() <= 8192 {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) {
                    let u = v.get("url").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
                    let t = v
                        .get("title")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .replace('\u{200b}', "")
                        .trim()
                        .to_string();
                    if u.starts_with("http://") || u.starts_with("https://") {
                        return EmbedTitleSignal::Spa { url: u, title: t };
                    }
                }
            }
        }
        return EmbedTitleSignal::Ignore;
    }
    if raw.starts_with('\u{2063}') || raw.contains("\u{2063}R") {
        return EmbedTitleSignal::Ignore;
    }
    EmbedTitleSignal::Title(raw.replace('\u{200b}', "").trim().to_string())
}

/// Sanitize a download filename from untrusted URL / Content-Disposition path into a single
/// safe leaf filename (no path separators, traversal, leading dots, or Windows reserved names).
pub(crate) fn sanitize_download_filename(candidate: &std::path::Path, url: &tauri::Url) -> String {
    let raw_name = candidate
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            url.path_segments()
                .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
                .map(str::to_string)
        })
        .unwrap_or_else(|| "download".to_string());

    let mut cleaned: String = raw_name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    cleaned = cleaned.trim().trim_start_matches('.').trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() {
        cleaned = "download".to_string();
    }
    let stem_upper = cleaned
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if matches!(
        stem_upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    ) {
        cleaned = format!("_{cleaned}");
    }
    if cleaned.chars().count() > 180 {
        cleaned = cleaned.chars().take(180).collect();
    }
    cleaned
}

pub(crate) fn unique_download_path(dir: &std::path::Path, safe_name: &str) -> std::path::PathBuf {
    let direct = dir.join(safe_name);
    if !direct.exists() {
        return direct;
    }
    let p = std::path::Path::new(safe_name);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = p.extension().and_then(|e| e.to_str());
    for i in 1..10_000u32 {
        let candidate_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({i}).{e}"),
            _ => format!("{stem} ({i})"),
        };
        let cand = dir.join(candidate_name);
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{stem}-{}", rand::random::<u32>()))
}

fn popup_embed_context_menu(app: &AppHandle, tab_key: &str, raw_json: &str) {
    use tauri::menu::{MenuBuilder, MenuItem, PredefinedMenuItem};

    let Ok(hit) = serde_json::from_str::<EmbedContextHit>(raw_json) else {
        return;
    };
    let valid_link = tauri::Url::parse(hit.link.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
        .map(|u| u.to_string());
    let sel_trimmed = hit.sel.trim().to_string();
    if let Ok(mut g) = EMBED_CTX_HIT.lock() {
        *g = Some(EmbedContextHit {
            tab_key: tab_key.to_string(),
            link: valid_link.clone().unwrap_or_default(),
            sel: sel_trimmed.clone(),
            edit: hit.edit,
        });
    }

    let Some(win) = app.get_window("main").or_else(|| app.get_window("ros")) else {
        return;
    };

    let mut mb = MenuBuilder::new(app);
    if valid_link.is_some() {
        if let Ok(i) = MenuItem::with_id(app, "br-ctx-open-tab", "Open Link in New Tab", true, None::<&str>) {
            mb = mb.item(&i);
        }
        if let Ok(i) = MenuItem::with_id(app, "br-ctx-open-win", "Open Link in New Window", true, None::<&str>) {
            mb = mb.item(&i);
        }
        if let Ok(i) = MenuItem::with_id(app, "br-ctx-copy-link", "Copy Link Address", true, None::<&str>) {
            mb = mb.item(&i);
        }
        if let Ok(i) = MenuItem::with_id(app, "br-ctx-open-ext", "Open Link in External Browser", true, None::<&str>) {
            mb = mb.item(&i);
        }
        if let Ok(sep) = PredefinedMenuItem::separator(app) {
            mb = mb.item(&sep);
        }
    }
    if hit.edit {
        if let Ok(i) = PredefinedMenuItem::cut(app, None) {
            mb = mb.item(&i);
        }
        if let Ok(i) = PredefinedMenuItem::copy(app, None) {
            mb = mb.item(&i);
        }
        if let Ok(i) = PredefinedMenuItem::paste(app, None) {
            mb = mb.item(&i);
        }
        if let Ok(i) = PredefinedMenuItem::select_all(app, None) {
            mb = mb.item(&i);
        }
        if let Ok(sep) = PredefinedMenuItem::separator(app) {
            mb = mb.item(&sep);
        }
    } else if !sel_trimmed.is_empty() {
        if let Ok(i) = PredefinedMenuItem::copy(app, None) {
            mb = mb.item(&i);
        }
        let preview: String = sel_trimmed.chars().take(26).collect();
        let ellipsis = if sel_trimmed.chars().count() > 26 { "…" } else { "" };
        let label = format!("Search DuckDuckGo for \"{preview}{ellipsis}\"");
        if let Ok(i) = MenuItem::with_id(app, "br-ctx-search-sel", label, true, None::<&str>) {
            mb = mb.item(&i);
        }
        if let Ok(sep) = PredefinedMenuItem::separator(app) {
            mb = mb.item(&sep);
        }
    }
    if let Ok(i) = MenuItem::with_id(app, "br-ctx-back", "Back", true, None::<&str>) {
        mb = mb.item(&i);
    }
    if let Ok(i) = MenuItem::with_id(app, "br-ctx-fwd", "Forward", true, None::<&str>) {
        mb = mb.item(&i);
    }
    if let Ok(i) = MenuItem::with_id(app, "br-ctx-reload", "Reload", true, None::<&str>) {
        mb = mb.item(&i);
    }
    if let Ok(sep) = PredefinedMenuItem::separator(app) {
        mb = mb.item(&sep);
    }
    if let Ok(i) = MenuItem::with_id(app, "br-ctx-copy-page", "Copy Page URL", true, None::<&str>) {
        mb = mb.item(&i);
    }
    if let Ok(ext_cfg) = EMBED_EXT_CONFIG.lock() {
        if ext_cfg.enabled && !ext_cfg.context_menus.is_empty() {
            let matching: Vec<(usize, &EmbedExtMenuItem)> = ext_cfg
                .context_menus
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    if item.contexts.is_empty() || item.contexts.iter().any(|c| c == "all" || c == "page") {
                        return true;
                    }
                    if !sel_trimmed.is_empty() && item.contexts.iter().any(|c| c == "selection") {
                        return true;
                    }
                    if valid_link.is_some() && item.contexts.iter().any(|c| c == "link") {
                        return true;
                    }
                    if hit.edit && item.contexts.iter().any(|c| c == "editable") {
                        return true;
                    }
                    false
                })
                .collect();
            if !matching.is_empty() {
                if let Ok(sep) = PredefinedMenuItem::separator(app) {
                    mb = mb.item(&sep);
                }
                for (idx, item) in matching {
                    let menu_id = format!("br-ctx-ext-{idx}");
                    if let Ok(mi) = MenuItem::with_id(app, menu_id, &item.title, true, None::<&str>) {
                        mb = mb.item(&mi);
                    }
                }
            }
        }
    }

    if let Ok(menu) = mb.build() {
        let _ = win.popup_menu(&menu);
    }
}

pub(crate) fn handle_browser_context_menu_event(app: &AppHandle, id: &str) -> bool {
    use tauri_plugin_clipboard_manager::ClipboardExt;

    if !id.starts_with("br-ctx-") {
        return false;
    }
    let hit = EMBED_CTX_HIT.lock().ok().and_then(|g| g.clone()).unwrap_or_default();
    let tab_key = if hit.tab_key.is_empty() {
        resolve_active_or_given_tab_key(None)
    } else {
        hit.tab_key.clone()
    };
    let label = embed_label_for_tab(&tab_key);
    match id {
        "br-ctx-open-tab" => {
            if let Ok(u) = tauri::Url::parse(&hit.link) {
                emit_embed_new_tab(app, &tab_key, &u);
            }
        }
        "br-ctx-open-win" => {
            if let Ok(u) = tauri::Url::parse(&hit.link) {
                emit_embed_new_win(app, &u);
            }
        }
        "br-ctx-search-sel" => {
            let q = hit.sel.trim();
            if !q.is_empty() {
                if let Ok(u) = tauri::Url::parse_with_params("https://duckduckgo.com/", &[("q", q)]) {
                    emit_embed_new_tab(app, &tab_key, &u);
                }
            }
        }
        "br-ctx-back" => {
            let app2 = app.clone();
            let tk = tab_key.clone();
            tauri::async_runtime::spawn(async move {
                let _ = browser_embed_history(app2, Some("back".into()), None, Some(tk)).await;
            });
        }
        "br-ctx-fwd" => {
            let app2 = app.clone();
            let tk = tab_key.clone();
            tauri::async_runtime::spawn(async move {
                let _ = browser_embed_history(app2, Some("forward".into()), None, Some(tk)).await;
            });
        }
        "br-ctx-reload" => {
            if let Some(wv) = app.get_webview(&label) {
                let _ = wv.eval("location.reload()");
            }
        }
        "br-ctx-copy-page" => {
            let cur = EMBED_TABS
                .lock()
                .ok()
                .and_then(|m| m.get(&tab_key).map(|r| r.url.clone()))
                .or_else(|| EMBED_URL.lock().ok().and_then(|g| g.clone()))
                .unwrap_or_default();
            if !cur.is_empty() && cur != "about:blank" {
                let _ = app.clipboard().write_text(cur);
            }
        }
        other if other.starts_with("br-ctx-ext-") => {
            let idx_opt = other.strip_prefix("br-ctx-ext-").and_then(|s| s.parse::<usize>().ok());
            let item_id = idx_opt.and_then(|idx| {
                EMBED_EXT_CONFIG
                    .lock()
                    .ok()
                    .and_then(|cfg| cfg.context_menus.get(idx).map(|m| m.id.clone()))
            });
            if let Some(menu_item_id) = item_id {
                let cur = EMBED_TABS
                    .lock()
                    .ok()
                    .and_then(|m| m.get(&tab_key).map(|r| r.url.clone()))
                    .or_else(|| EMBED_URL.lock().ok().and_then(|g| g.clone()))
                    .unwrap_or_default();
                let payload = serde_json::json!({
                    "tabId": tab_key,
                    "menuItemId": menu_item_id,
                    "pageUrl": cur,
                    "linkUrl": hit.link,
                    "selectionText": hit.sel,
                });
                crate::emit_log(app, "BROWSER_EXT_CTX", "info", &payload.to_string());
            }
        }
        _ => return false,
    }
    true
}

/// Main-frame enhancement & MV3 isolated-world extension script builder for `ros-embed`
/// (zero Tauri IPC exposed to remote pages):
/// 1. Suppresses the raw WebView Inspect menu and signals a native OS context menu via per-view nonce.
/// 2. Routes trusted Cmd/Ctrl-click and middle-click on `<a href>` into a new Browser tab, and trusted
///    wallet/SIWM URI clicks (even with `target="_blank"` or inside open Shadow DOMs) into `BROWSER_URI`.
/// 3. Tracks SPA `history.pushState` / `replaceState` / `popstate` / `hashchange` via a serialized FIFO
///    title-signal queue so concurrent signals never coalesce.
/// 4. When an MV3 extension bundle (e.g. XMRadar v0.6.27) is configured, runs its MAIN-world script and
///    executes its content script inside a lexical Isolated-World closure where `globalThis.browser` and
///    `globalThis.chrome` are completely hidden from the untrusted web page.
pub(crate) fn build_embed_init_script(
    nonce: &str,
    tab_key: &str,
    ext_channel: &str,
    ext_secret: &str,
) -> String {
    let nonce_lit = serde_json::to_string(nonce).unwrap_or_else(|_| "\"\"".into());
    let tab_lit = serde_json::to_string(tab_key).unwrap_or_else(|_| "\"default\"".into());
    let chan_lit = serde_json::to_string(ext_channel).unwrap_or_else(|_| "\"\"".into());
    let sec_lit = serde_json::to_string(ext_secret).unwrap_or_else(|_| "\"\"".into());

    let ext_snapshot = EMBED_EXT_CONFIG.lock().ok().map(|c| c.clone()).unwrap_or_default();

    let mut out = format!(
        r#"(function(){{
  var NONCE = {nonce_lit};
  var TAB_ID = {tab_lit};
  var _addEL = EventTarget.prototype.addEventListener;
  var _stopImm = Event.prototype.stopImmediatePropagation;
  if (window.top !== window) {{
    document.addEventListener('contextmenu', function(e){{ e.preventDefault(); }}, true);
    return;
  }}
  if (window.__ripleyEmbedInit) return;
  window.__ripleyEmbedInit = true;

  var _sigQ = [];
  var _sigBusy = false;
  var _savedTitle = '';
  function _drainSignals() {{
    if (_sigQ.length === 0) {{
      _sigBusy = false;
      if ((document.title || '').indexOf('\u2063') !== -1) {{
        document.title = _savedTitle;
      }}
      return;
    }}
    _sigBusy = true;
    var cur = document.title || '';
    var sigIdx = cur.indexOf('\u2063');
    if (sigIdx === -1) _savedTitle = cur;
    else if (sigIdx > 0) _savedTitle = cur.slice(0, sigIdx).trim();
    var item = _sigQ.shift();
    document.title = '\u2063' + item.p + ':' + NONCE + ':' + item.b;
    setTimeout(_drainSignals, 10);
  }}
  function sendTitleSignal(prefix, body) {{
    _sigQ.push({{ p: prefix, b: body }});
    if (!_sigBusy) _drainSignals();
  }}
  function sendNavSignal(prefix, body) {{
    location.href = 'ripley-embed-sig:' + NONCE + ':' + prefix + ':' + encodeURIComponent(String(body == null ? '' : body));
  }}

  function findAnchorEl(e) {{
    var path = e.composedPath ? e.composedPath() : [e.target];
    for (var i = 0; i < path.length; i++) {{
      var n = path[i];
      if (n && n.tagName === 'A' && n.hasAttribute('href')) {{
        return n;
      }}
    }}
    return null;
  }}

  function findAnchorHref(e) {{
    var a = findAnchorEl(e);
    return a ? String(a.getAttribute('href') || '').trim() : '';
  }}

  function findLink(e) {{
    var raw = findAnchorHref(e);
    if (!raw) return '';
    try {{
      var u = new URL(raw, location.href);
      if (u.protocol === 'http:' || u.protocol === 'https:') return u.href;
    }} catch (_) {{}}
    return '';
  }}

  function isNewTabTarget(a) {{
    if (!a) return false;
    var t = String(a.getAttribute('target') || '').trim();
    if (!t && document.querySelector) {{
      var baseEl = document.querySelector('base[target]');
      if (baseEl) t = String(baseEl.getAttribute('target') || '').trim();
    }}
    if (!t) return false;
    return !/^_(?:self|parent|top)$/i.test(t);
  }}

  function isEditable(el) {{
    if (!el || el.nodeType !== 1) return false;
    if (el.isContentEditable) return true;
    var tag = (el.tagName || '').toUpperCase();
    if (tag === 'TEXTAREA') return !el.readOnly && !el.disabled;
    if (tag === 'INPUT') {{
      var t = (el.type || 'text').toLowerCase();
      return !el.readOnly && !el.disabled && !/^(button|submit|reset|checkbox|radio|range|color|file|image|hidden)$/.test(t);
    }}
    return false;
  }}

  function onCaptureContextMenu(e) {{
    e.preventDefault();
    if (!e.isTrusted) return;
    var link = findLink(e);
    var sel = '';
    try {{ sel = String(window.getSelection ? window.getSelection() : '').trim().slice(0, 600); }} catch (_) {{}}
    var edit = isEditable(e.target);
    sendNavSignal('RCTX', JSON.stringify({{ link: link, sel: sel, edit: edit }}));
  }}

  function onCaptureClick(e) {{
    if (!e.isTrusted || e.defaultPrevented || e.button !== 0) return;
    var raw = findAnchorHref(e);
    if (raw && /^(?:monero|bitcoin|lightning|solana|ethereum|xmr402|ripley|monero-signin):/i.test(raw)) {{
      e.preventDefault();
      e.stopPropagation();
      sendNavSignal('RURI', raw);
      return;
    }}
    if (e.metaKey || e.ctrlKey) {{
      var link = findLink(e);
      if (!link) return;
      e.preventDefault();
      e.stopPropagation();
      sendNavSignal('RNEWTAB', link);
      return;
    }}
    if (e.shiftKey && !e.altKey) {{
      var winLink = findLink(e);
      if (!winLink) return;
      e.preventDefault();
      e.stopPropagation();
      sendNavSignal('RNEWWIN', winLink);
    }}
  }}

  function onBubbleClick(e) {{
    if (!e.isTrusted || e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    var a = findAnchorEl(e);
    if (!isNewTabTarget(a) || a.hasAttribute('download')) return;
    var link = findLink(e);
    if (!link) return;
    e.preventDefault();
    sendNavSignal('RNEWTAB', link);
  }}

  function onCaptureAuxClick(e) {{
    if (!e.isTrusted || e.defaultPrevented || e.button !== 1) return;
    var link = findLink(e);
    if (!link) return;
    e.preventDefault();
    e.stopPropagation();
    sendNavSignal('RNEWTAB', link);
  }}

  document.addEventListener('contextmenu', onCaptureContextMenu, true);
  document.addEventListener('click', onCaptureClick, true);
  document.addEventListener('click', onBubbleClick, false);
  document.addEventListener('auxclick', onCaptureAuxClick, true);

  if (typeof Element !== 'undefined' && Element.prototype && typeof Element.prototype.attachShadow === 'function') {{
    var _origAttachShadow = Element.prototype.attachShadow;
    Element.prototype.attachShadow = function(init) {{
      var sr = _origAttachShadow.apply(this, arguments);
      if (init && init.mode === 'closed' && sr && typeof sr.addEventListener === 'function') {{
        sr.addEventListener('contextmenu', onCaptureContextMenu, true);
        sr.addEventListener('click', onCaptureClick, true);
        sr.addEventListener('click', onBubbleClick, false);
        sr.addEventListener('auxclick', onCaptureAuxClick, true);
      }}
      return sr;
    }};
  }}

  var _origWinOpen = window.open;
  window.open = function(url, target) {{
    if (url != null && String(url).trim() !== '') {{
      var tgt = target == null ? '' : String(target).trim();
      if (!tgt || !/^_(?:self|parent|top)$/i.test(tgt)) {{
        try {{
          var u = new URL(String(url), location.href);
          if (u.protocol === 'http:' || u.protocol === 'https:') {{
            sendNavSignal('RNEWTAB', u.href);
            return null;
          }}
        }} catch (_) {{}}
      }}
    }}
    return _origWinOpen ? _origWinOpen.apply(this, arguments) : null;
  }};

  document.addEventListener('keydown', function(e){{
    if (!e.isTrusted || e.defaultPrevented) return;
    var mod = e.metaKey || e.ctrlKey;
    if (!mod || e.altKey) return;
    var k = String(e.key || '').toLowerCase();
    var cmd = '';
    if (k === 'w') cmd = e.shiftKey ? 'close-win' : 'close-tab';
    else if (k === 't') cmd = e.shiftKey ? 'reopen-tab' : 'new-tab';
    else if (k === 'n' && !e.shiftKey) cmd = 'new-win';
    else if (k === 'l' && !e.shiftKey) cmd = 'focus-addr';
    else if (k === 'r' && !e.shiftKey) cmd = 'reload';
    else if (k === 'f' && !e.shiftKey) cmd = 'find';
    else if (k === 'd' && !e.shiftKey) cmd = 'bookmark';
    else if (e.key === '[' && !e.shiftKey) cmd = 'back';
    else if (e.key === ']' && !e.shiftKey) cmd = 'forward';
    else if (!e.shiftKey && /^[1-9]$/.test(k)) cmd = 'tab-' + k;
    if (cmd) {{
      e.preventDefault();
      e.stopPropagation();
      sendNavSignal('RKEY', cmd);
    }}
  }}, true);

  var lastHref = location.href;
  var syncScheduled = false;
  function notifySpaRoute() {{
    if (syncScheduled) return;
    syncScheduled = true;
    setTimeout(function(){{
      syncScheduled = false;
      if (location.href === lastHref) return;
      lastHref = location.href;
      var cur = document.title || '';
      if (cur.indexOf('\u2063') === 0) cur = _savedTitle;
      sendTitleSignal('RSPA', JSON.stringify({{ url: location.href, title: cur }}));
    }}, 25);
  }}
  ['pushState', 'replaceState'].forEach(function(fn){{
    var orig = history[fn];
    if (typeof orig === 'function') {{
      history[fn] = function(){{
        var r = orig.apply(this, arguments);
        notifySpaRoute();
        return r;
      }};
    }}
  }});
  window.addEventListener('popstate', notifySpaRoute);
  window.addEventListener('hashchange', notifySpaRoute);
"#
    );

    if ext_snapshot.enabled && !ext_snapshot.isolated_script.is_empty() {
        let manifest_lit = if ext_snapshot.manifest_json.trim().is_empty() {
            "\"{}\"".to_string()
        } else {
            serde_json::to_string(&ext_snapshot.manifest_json).unwrap_or_else(|_| "\"{}\"".into())
        };
        let base_lit = serde_json::to_string(&ext_snapshot.ext_base_url)
            .unwrap_or_else(|_| "\"/extensions/xmradar/\"".into());
        let css_lit = serde_json::to_string(&ext_snapshot.content_css)
            .unwrap_or_else(|_| "\"\"".into());

        if !ext_snapshot.x_main_script.trim().is_empty() {
            out.push_str("\n  try {\n");
            out.push_str(&ext_snapshot.x_main_script);
            out.push_str("\n  } catch (_extMainErr) {}\n");
        }

        out.push_str(&format!(
            r#"
  (function() {{
    var EXT_CHANNEL = {chan_lit};
    var EXT_SECRET = {sec_lit};
    var EXT_BASE = String({base_lit} || '/extensions/xmradar/').replace(/\/?$/, '/');
    var CONTENT_CSS = {css_lit};
    var MANIFEST = {{}};
    try {{ MANIFEST = JSON.parse({manifest_lit}); }} catch (_) {{}}

    var _reqSeq = 0;
    var _chunkSeq = 0;
    var _pending = new Map();
    var _msgListeners = new Set();
    var _storageListeners = {{ all: new Set(), local: new Set(), sync: new Set(), session: new Set() }};

    function makeEvent(set) {{
      return {{
        addListener: function(fn) {{ if (typeof fn === 'function') set.add(fn); }},
        removeListener: function(fn) {{ set.delete(fn); }},
        hasListener: function(fn) {{ return set.has(fn); }}
      }};
    }}

    function sendExtPayload(obj) {{
      var raw = JSON.stringify(obj);
      if (raw.length <= 6000) {{
        sendTitleSignal('REXT', raw);
        return;
      }}
      var cid = 'c' + (++_chunkSeq);
      var size = 6000;
      var total = Math.ceil(raw.length / size);
      for (var i = 0; i < total; i++) {{
        sendTitleSignal('REXTC', cid + ':' + i + '/' + total + ':' + raw.slice(i * size, (i + 1) * size));
      }}
    }}

    function extRpc(method, params) {{
      return new Promise(function(resolve, reject) {{
        var id = 'r' + (++_reqSeq);
        var timer = setTimeout(function() {{
          if (_pending.delete(id)) reject(new Error(method + ' timed out'));
        }}, 300000);
        _pending.set(id, {{ resolve: resolve, reject: reject, timer: timer }});
        sendExtPayload({{ kind: 'rpc', reqId: id, method: method, params: params || {{}} }});
      }});
    }}

    _addEL.call(window, '__ripley_ext_' + EXT_CHANNEL, function(ev) {{
      _stopImm.call(ev);
      var d = ev && ev.detail;
      if (!d || d.token !== EXT_SECRET || !d.msg) return;
      var m = d.msg;
      if (m.kind === 'reply' && m.reqId) {{
        var p = _pending.get(m.reqId);
        if (!p) return;
        _pending.delete(m.reqId);
        clearTimeout(p.timer);
        if (m.ok) p.resolve(m.value);
        else p.reject(new Error(m.error || 'Extension error'));
        return;
      }}
      if (m.kind === 'storage-changed' && m.changes) {{
        var area = m.area || 'local';
        if (_storageListeners[area]) {{
          _storageListeners[area].forEach(function(fn) {{ try {{ fn(m.changes); }} catch (_) {{}} }});
        }}
        _storageListeners.all.forEach(function(fn) {{ try {{ fn(m.changes, area); }} catch (_) {{}} }});
        return;
      }}
      if (m.kind === 'runtime-msg') {{
        var listeners = Array.from(_msgListeners);
        var answered = false;
        var finish = function(ok, val, err) {{
          if (answered || !m.reqId) return;
          answered = true;
          sendExtPayload({{ kind: 'tab-reply', reqId: m.reqId, ok: ok, value: val, error: err }});
        }};
        for (var i = 0; i < listeners.length; i++) {{
          try {{
            var asyncHold = false;
            var res = listeners[i](m.message, m.sender || {{ id: 'xmradar@ripley' }}, function(resp) {{
              finish(true, resp);
            }});
            if (res === true) {{
              asyncHold = true;
            }} else if (res && typeof res.then === 'function') {{
              asyncHold = true;
              res.then(function(v) {{ finish(true, v); }}, function(e) {{ finish(false, undefined, String(e && e.message || e)); }});
            }}
            if (asyncHold) return;
          }} catch (e) {{
            finish(false, undefined, String(e && e.message || e));
            return;
          }}
        }}
        finish(true, undefined);
      }}
    }}, true);

    function makeStorageArea(area) {{
      return {{
        get: function(keys) {{ return extRpc('storage.get', {{ area: area, keys: keys === undefined ? null : keys }}); }},
        set: function(items) {{ return extRpc('storage.set', {{ area: area, items: items || {{}} }}); }},
        remove: function(keys) {{ return extRpc('storage.remove', {{ area: area, keys: keys }}); }},
        clear: function() {{ return extRpc('storage.clear', {{ area: area }}); }},
        onChanged: makeEvent(_storageListeners[area])
      }};
    }}

    var extBrowser = {{
      runtime: {{
        id: 'xmradar@ripley',
        lastError: undefined,
        getManifest: function() {{ return MANIFEST; }},
        getURL: function(p) {{ return EXT_BASE + String(p || '').replace(/^\/+/, ''); }},
        sendMessage: function(msg) {{ return extRpc('runtime.sendMessage', {{ message: msg, url: location.href }}); }},
        onMessage: makeEvent(_msgListeners),
        connect: function(info) {{
          var noop = makeEvent(new Set());
          return {{ name: (info && info.name) || '', postMessage: function(){{}}, disconnect: function(){{}}, onMessage: noop, onDisconnect: noop }};
        }},
        onConnect: makeEvent(new Set())
      }},
      storage: {{
        local: makeStorageArea('local'),
        sync: makeStorageArea('sync'),
        session: makeStorageArea('session'),
        onChanged: makeEvent(_storageListeners.all)
      }},
      i18n: {{
        getMessage: function(k) {{ return String(k || ''); }}
      }}
    }};

    var nativeFetch = window.fetch ? window.fetch.bind(window) : null;
    var cssTargetUrl = extBrowser.runtime.getURL('/content-scripts/content.css');
    function extFetch(input, init) {{
      var u = typeof input === 'string' ? input : (input && input.url ? String(input.url) : String(input));
      if (u === cssTargetUrl || u.indexOf('/extensions/xmradar/content-scripts/content.css') !== -1) {{
        return Promise.resolve(new Response(CONTENT_CSS, {{ status: 200, headers: {{ 'content-type': 'text/css; charset=utf-8' }} }}));
      }}
      return nativeFetch(input, init);
    }}

    var localContentSlot = undefined;
    var isolatedGlobal = new Proxy(window, {{
      get: function(target, prop) {{
        if (prop === 'browser' || prop === 'chrome') return extBrowser;
        if (prop === 'fetch') return extFetch;
        if (prop === 'content' && localContentSlot !== undefined) return localContentSlot;
        var desc = Reflect.getOwnPropertyDescriptor(target, prop) ||
          Reflect.getOwnPropertyDescriptor(Object.getPrototypeOf(target) || {{}}, prop);
        if (desc && desc.get) return desc.get.call(target);
        var val = Reflect.get(target, prop, target);
        if (typeof val === 'function' && !val.prototype) return val.bind(target);
        return val;
      }},
      set: function(target, prop, value) {{
        if (prop === 'content') {{
          localContentSlot = value;
          return true;
        }}
        return Reflect.set(target, prop, value, target);
      }}
    }});

    try {{
      (function(globalThis, browser, chrome, fetch) {{
"#
        ));
        out.push_str(&ext_snapshot.isolated_script);
        out.push_str(
            r#"
      })(isolatedGlobal, extBrowser, extBrowser, extFetch);
    } catch (_extErr) {
      try { console.error('[ripley-ext] content script error:', _extErr); } catch (_) {}
    }
  })();
"#,
        );
    }

    out.push_str("\n})();");
    out
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn browser_embed_open(
    app: AppHandle,
    url: String,
    mode: Option<String>,
    proxy: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    bg: Option<String>,
    zoom: Option<f64>,
    tab_id: Option<String>,
) -> Result<bool, String> {
    let parsed: tauri::Url = url.parse().map_err(|e| format!("invalid url: {e}"))?;
    let tab_key = sanitize_embed_tab_key(tab_id.as_deref());
    let label = embed_label_for_tab(&tab_key);
    let effective_mode =
        Some(mode.clone().unwrap_or_else(|| crate::wallet::scanner::read_routing_mode(&app)));
    let effective_proxy =
        proxy.or_else(|| Some(crate::wallet::scanner::read_proxy_address(&app)));
    crate::tor::set_embed_tab_domain(&tab_key, parsed.host_str());
    let embed_scope = embed_proxy_scope_for_tab(&tab_key);
    let proxy_url = resolve_scoped_browser_proxy(
        &app,
        &parsed,
        &effective_mode,
        &effective_proxy,
        &embed_scope,
    )?;
    let via = proxy_url
        .as_ref()
        .map(|u| u.to_string())
        .unwrap_or_else(|| "direct".into());
    crate::emit_log(
        &app,
        "BROWSER",
        "info",
        &format!(
            "embed[{}] {} · mode={} · via {}",
            tab_key,
            parsed.host_str().unwrap_or("?"),
            effective_mode.as_deref().unwrap_or("?"),
            via
        ),
    );
    // Recreate this tab's webview if it already exists, or evict the oldest inactive tab
    // when exceeding MAX_EMBED_TABS, and hide all other open tabs so only this tab shows.
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.close();
    }
    let mut evicted_tab: Option<(String, String)> = None;
    let other_labels: Vec<String> = if let Ok(mut map) = EMBED_TABS.lock() {
        if !map.contains_key(&tab_key) && map.len() >= MAX_EMBED_TABS {
            if let Some((old_key, old_rec)) = map
                .iter()
                .filter(|(k, _)| k.as_str() != tab_key)
                .min_by_key(|(_, r)| r.seq)
                .map(|(k, r)| (k.clone(), r.clone()))
            {
                map.remove(&old_key);
                evicted_tab = Some((old_key, old_rec.label));
            }
        }
        map.iter()
            .filter(|(k, _)| k.as_str() != tab_key)
            .map(|(_, r)| r.label.clone())
            .collect()
    } else {
        Vec::new()
    };
    if let Some((ev_key, ev_label)) = evicted_tab {
        if let Some(wv) = app.get_webview(&ev_label) {
            let _ = wv.close();
        }
        crate::tor::clear_embed_tab_domain(&ev_key);
        #[cfg(target_os = "windows")]
        crate::tor::stop_webview_listener(&format!("browser-embed:{ev_key}"));
        crate::emit_log(&app, "BROWSER_TAB_HIBERNATED", "info", &ev_key);
    }
    if tab_key == "default" {
        for other_lbl in other_labels {
            if let Some(wv) = app.get_webview(&other_lbl) {
                let _ = wv.hide();
            }
        }
    }

    let win = app
        .get_window("main")
        .or_else(|| app.get_window("ros"))
        .ok_or_else(|| "no main window".to_string())?;
    if let (Ok(sz), Ok(sf)) = (win.inner_size(), win.scale_factor()) {
        let (lw, lh) = (sz.width as f64 / sf, sz.height as f64 / sf);
        crate::emit_log(&app, "BROWSER", "info", &format!(
            "embed[{}] recv x={:.0} y={:.0} w={:.0} h={:.0} | win {:.0}x{:.0} @{:.2}x | right-gap={:.0} bottom-gap={:.0}",
            tab_key, x, y, w, h, lw, lh, sf, lw - (x + w), lh - (y + h)));
    }
    let app_ev = app.clone();
    let app_nav = app.clone();
    let app_new = app.clone();
    let app_title = app.clone();
    let app_dl = app.clone();
    let (nonce, ext_channel, ext_secret) = {
        use rand::Rng;
        let mut rng = rand::thread_rng();
        let b1: [u8; 16] = rng.gen();
        let b2: [u8; 16] = rng.gen();
        let b3: [u8; 16] = rng.gen();
        (hex::encode(b1), hex::encode(b2), hex::encode(b3))
    };
    let nav_nonce = nonce.clone();
    let title_nonce = nonce.clone();
    let tk_nav = tab_key.clone();
    let tk_new = tab_key.clone();
    let tk_title = tab_key.clone();
    let tk_dl = tab_key.clone();
    let tk_load = tab_key.clone();
    let z = zoom.unwrap_or(1.0);
    let init_script = build_embed_init_script(&nonce, &tab_key, &ext_channel, &ext_secret);
    let mut b =
        tauri::WebviewBuilder::new(&label, tauri::WebviewUrl::External(parsed.clone()))
            .accept_first_mouse(true)
            .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled)
            .initialization_script(&init_script)
            .on_navigation(move |url| {
                if url.scheme().eq_ignore_ascii_case("ripley-embed-sig") {
                    if let Some(sig) = parse_embed_nav_signal(url, &nav_nonce) {
                        match sig {
                            EmbedTitleSignal::ContextMenu(raw_json) => {
                                popup_embed_context_menu(&app_nav, &tk_nav, &raw_json);
                            }
                            EmbedTitleSignal::NewTab(raw_url) => {
                                if let Ok(u) = tauri::Url::parse(raw_url.trim()) {
                                    emit_embed_new_tab(&app_nav, &tk_nav, &u);
                                }
                            }
                            EmbedTitleSignal::NewWin(raw_url) => {
                                if let Ok(u) = tauri::Url::parse(raw_url.trim()) {
                                    emit_embed_new_win(&app_nav, &u);
                                }
                            }
                            EmbedTitleSignal::Shortcut(cmd) => {
                                let msg = if tk_nav == "default" {
                                    cmd
                                } else {
                                    format!("@{tk_nav}|{cmd}")
                                };
                                crate::emit_log(&app_nav, "BROWSER_SHORTCUT", "info", &msg);
                            }
                            EmbedTitleSignal::Uri(raw_uri) => {
                                crate::emit_log(&app_nav, "BROWSER_URI", "info", &raw_uri);
                            }
                            _ => {}
                        }
                    }
                    return false;
                }
                match embed_navigation_route(url) {
                    EmbedNav::Load => true,
                    EmbedNav::Forward(source) => {
                        crate::emit_log(&app_nav, source, "info", url.as_str());
                        false
                    }
                    EmbedNav::Refuse => {
                        crate::emit_log(
                            &app_nav,
                            "BROWSER",
                            "warn",
                            &format!("navigation refused ({})", url.scheme()),
                        );
                        false
                    }
                }
            })
            .on_new_window(move |url, _features| {
                match embed_new_window_route(&url) {
                    Some("DEEP_LINK") => {
                        crate::emit_log(&app_new, "DEEP_LINK", "info", url.as_str());
                    }
                    Some("BROWSER_NEW_TAB") => {
                        emit_embed_new_tab(&app_new, &tk_new, &url);
                    }
                    _ => {}
                }
                tauri::webview::NewWindowResponse::Deny
            })
            .on_document_title_changed(move |_wv, raw_title| {
                match parse_embed_title_signal(&raw_title, &title_nonce) {
                    EmbedTitleSignal::ContextMenu(raw_json) => {
                        popup_embed_context_menu(&app_title, &tk_title, &raw_json);
                    }
                    EmbedTitleSignal::NewTab(raw_url) => {
                        if let Ok(u) = tauri::Url::parse(raw_url.trim()) {
                            emit_embed_new_tab(&app_title, &tk_title, &u);
                        }
                    }
                    EmbedTitleSignal::NewWin(raw_url) => {
                        if let Ok(u) = tauri::Url::parse(raw_url.trim()) {
                            emit_embed_new_win(&app_title, &u);
                        }
                    }
                    EmbedTitleSignal::Shortcut(cmd) => {
                        let msg = if tk_title == "default" {
                            cmd
                        } else {
                            format!("@{tk_title}|{cmd}")
                        };
                        crate::emit_log(&app_title, "BROWSER_SHORTCUT", "info", &msg);
                    }
                    EmbedTitleSignal::Uri(raw_uri) => {
                        crate::emit_log(&app_title, "BROWSER_URI", "info", &raw_uri);
                    }
                    EmbedTitleSignal::Ext(raw_payload) => {
                        let cur_url = EMBED_TABS
                            .lock()
                            .ok()
                            .and_then(|m| m.get(&tk_title).map(|r| r.url.clone()))
                            .or_else(|| EMBED_URL.lock().ok().and_then(|g| g.clone()))
                            .unwrap_or_default();
                        let envelope = serde_json::json!({
                            "tabId": tk_title,
                            "url": cur_url,
                            "payload": raw_payload,
                        });
                        crate::emit_log(&app_title, "BROWSER_EXT", "info", &envelope.to_string());
                    }
                    EmbedTitleSignal::ExtChunk { id, idx, total, data } => {
                        if let Some(full_payload) =
                            reassemble_ext_chunk(&tk_title, &id, idx, total, data)
                        {
                            let cur_url = EMBED_TABS
                                .lock()
                                .ok()
                                .and_then(|m| m.get(&tk_title).map(|r| r.url.clone()))
                                .or_else(|| EMBED_URL.lock().ok().and_then(|g| g.clone()))
                                .unwrap_or_default();
                            let envelope = serde_json::json!({
                                "tabId": tk_title,
                                "url": cur_url,
                                "payload": full_payload,
                            });
                            crate::emit_log(&app_title, "BROWSER_EXT", "info", &envelope.to_string());
                        }
                    }
                    EmbedTitleSignal::Spa { url: spa_url, title: clean_title } => {
                        if let Ok(mut map) = EMBED_TABS.lock() {
                            if let Some(rec) = map.get_mut(&tk_title) {
                                rec.url = spa_url.clone();
                            }
                        }
                        if EMBED_ACTIVE_KEY
                            .lock()
                            .ok()
                            .and_then(|g| g.clone())
                            .as_deref()
                            == Some(tk_title.as_str())
                        {
                            if let Ok(mut g) = EMBED_URL.lock() {
                                *g = Some(spa_url.clone());
                            }
                        }
                        let payload = serde_json::json!({
                            "tabId": tk_title,
                            "url": spa_url,
                            "title": clean_title,
                        });
                        crate::emit_log(&app_title, "BROWSER_META", "info", &payload.to_string());
                    }
                    EmbedTitleSignal::Title(clean_title) => {
                        // Never call `wv.url()` here (WKWebView nil-URL panic hazard); read our tracked tab URL.
                        let cur_url = EMBED_TABS
                            .lock()
                            .ok()
                            .and_then(|m| m.get(&tk_title).map(|r| r.url.clone()))
                            .or_else(|| EMBED_URL.lock().ok().and_then(|g| g.clone()))
                            .unwrap_or_default();
                        let payload = serde_json::json!({
                            "tabId": tk_title,
                            "url": cur_url,
                            "title": clean_title,
                        });
                        crate::emit_log(&app_title, "BROWSER_META", "info", &payload.to_string());
                    }
                    EmbedTitleSignal::Ignore => {}
                }
            })
            .on_download(move |_wv, ev| match ev {
                tauri::webview::DownloadEvent::Requested { url, destination } => {
                    if matches!(url.scheme(), "http" | "https")
                        && guard_browser_target_for_tab(&app_dl, &tk_dl, &url).is_err()
                    {
                        let payload = serde_json::json!({
                            "phase": "fail",
                            "error": "Download blocked due to routing mode change",
                        });
                        crate::emit_log(&app_dl, "BROWSER_DOWNLOAD", "warn", &payload.to_string());
                        return false;
                    }
                    let dir = match crate::paths::download_dir(&app_dl) {
                        Ok(d) => d,
                        Err(err) => {
                            let payload = serde_json::json!({ "phase": "fail", "error": err });
                            crate::emit_log(
                                &app_dl,
                                "BROWSER_DOWNLOAD",
                                "warn",
                                &payload.to_string(),
                            );
                            return false;
                        }
                    };
                    let safe_name = sanitize_download_filename(destination.as_path(), &url);
                    let target = unique_download_path(&dir, &safe_name);
                    let final_name = target
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&safe_name)
                        .to_string();
                    *destination = target;
                    let payload = serde_json::json!({ "phase": "start", "name": final_name });
                    crate::emit_log(&app_dl, "BROWSER_DOWNLOAD", "info", &payload.to_string());
                    true
                }
                tauri::webview::DownloadEvent::Finished { url, path, success } => {
                    let name = path
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| sanitize_download_filename(std::path::Path::new(""), &url));
                    let payload = serde_json::json!({
                        "phase": if success { "done" } else { "fail" },
                        "name": name,
                    });
                    crate::emit_log(&app_dl, "BROWSER_DOWNLOAD", "info", &payload.to_string());
                    true
                }
                _ => false,
            })
            .on_page_load(move |wv, payload| {
                let phase = match payload.event() {
                    tauri::webview::PageLoadEvent::Started => "start",
                    _ => "end",
                };
                if phase == "start" {
                    crate::tor::set_embed_tab_domain(&tk_load, payload.url().host_str());
                }
                if phase == "end" {
                    embed_pin_zoom(&app_ev, &wv, z);
                }
                let u_str = payload.url().to_string();
                if let Ok(mut map) = EMBED_TABS.lock() {
                    if let Some(rec) = map.get_mut(&tk_load) {
                        rec.url = u_str.clone();
                    }
                }
                if EMBED_ACTIVE_KEY
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .as_deref()
                    == Some(tk_load.as_str())
                {
                    if let Ok(mut g) = EMBED_URL.lock() {
                        *g = Some(u_str.clone());
                    }
                }
                let msg = if tk_load == "default" {
                    format!("{phase}|{u_str}")
                } else {
                    format!("@{tk_load}|{phase}|{u_str}")
                };
                crate::emit_log(&app_ev, "BROWSER_LOAD", "info", &msg);
            });
    #[cfg(target_os = "macos")]
    {
        if crate::paths::is_portable() {
            b = b.incognito(true);
        } else if macos_has_custom_datastore() {
            b = b.data_store_identifier(BROWSER_STORE_ID);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let base_dir = match crate::paths::webview_dir("browser-embed") {
            Some(d) => {
                crate::paths::audit_confined_tree(&d)?;
                d
            }
            None => crate::paths::data_dir(&app)?.join("browser-embed-webview"),
        };
        #[cfg(target_os = "windows")]
        let dir = if proxy_url.is_some() {
            // WebView2 requires distinct userDataFolders when child WebViews carry distinct `--proxy-server` ports.
            let sub = base_dir.join(&tab_key);
            if crate::paths::is_portable() {
                crate::paths::ensure_app_subdir(&sub)?;
                crate::paths::audit_confined_tree(&sub)?;
            }
            sub
        } else {
            base_dir
        };
        #[cfg(not(target_os = "windows"))]
        let dir = base_dir;
        b = b.data_directory(dir);
    }
    let has_proxy = proxy_url.is_some();
    if let Some(pu) = proxy_url {
        b = b.proxy_url(pu);
    }
    if let Some(c) = bg.as_deref().and_then(parse_rgb) {
        b = b.background_color(c);
    }
    #[cfg(target_os = "macos")]
    reset_macos_datastore_proxy_if_direct(&app, BROWSER_STORE_ID, has_proxy).await;
    let wv = win
        .add_child(
            b,
            tauri::LogicalPosition::new(x, y),
            tauri::LogicalSize::new(w, h),
        )
        .map_err(|e| e.to_string())?;
    let _ = &wv;
    let created_mode = mode
        .clone()
        .unwrap_or_else(|| crate::wallet::scanner::read_routing_mode(&app));
    let seq = EMBED_TAB_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut map) = EMBED_TABS.lock() {
        map.insert(
            tab_key.clone(),
            EmbedTabRecord {
                label,
                mode: created_mode.clone(),
                url: parsed.to_string(),
                seq,
                ext_channel,
                ext_secret,
            },
        );
    }
    if let Ok(mut g) = EMBED_ACTIVE_KEY.lock() {
        *g = Some(tab_key);
    }
    if let Ok(mut g) = EMBED_MODE.lock() {
        *g = Some(created_mode);
    }
    if let Ok(mut g) = EMBED_URL.lock() {
        *g = Some(parsed.to_string());
    }
    Ok(true)
}

#[tauri::command]
pub fn browser_embed_bounds(
    app: AppHandle,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    tab_id: Option<String>,
) -> Result<(), String> {
    if let Some(raw) = tab_id.as_deref().filter(|s| !s.trim().is_empty()) {
        let key = sanitize_embed_tab_key(Some(raw));
        let label = embed_label_for_tab(&key);
        if let Some(wv) = app.get_webview(&label) {
            wv.set_position(tauri::LogicalPosition::new(x, y))
                .map_err(|e| e.to_string())?;
            wv.set_size(tauri::LogicalSize::new(w, h))
                .map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    let labels: Vec<String> = EMBED_TABS
        .lock()
        .ok()
        .map(|m| m.values().map(|r| r.label.clone()).collect())
        .unwrap_or_else(|| vec![EMBED_LABEL.to_string()]);
    for lbl in labels {
        if let Some(wv) = app.get_webview(&lbl) {
            wv.set_position(tauri::LogicalPosition::new(x, y))
                .map_err(|e| e.to_string())?;
            wv.set_size(tauri::LogicalSize::new(w, h))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn browser_embed_navigate(
    app: AppHandle,
    url: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let parsed: tauri::Url = url.parse().map_err(|e| format!("invalid url: {e}"))?;
    let key = resolve_active_or_given_tab_key(tab_id.as_deref());
    let label = embed_label_for_tab(&key);
    guard_browser_target_for_tab(&app, &key, &parsed)?;
    crate::tor::set_embed_tab_domain(&key, parsed.host_str());
    match app.get_webview(&label) {
        Some(wv) => {
            crate::emit_log(
                &app,
                "BROWSER",
                "info",
                &format!("embed[{}] navigate {}", key, parsed.host_str().unwrap_or("?")),
            );
            let prev_url = EMBED_TABS
                .lock()
                .ok()
                .and_then(|m| m.get(&key).map(|r| r.url.clone()))
                .or_else(|| EMBED_URL.lock().ok().and_then(|g| g.clone()));
            let same_doc_query_change = prev_url
                .as_deref()
                .and_then(|s| s.parse::<tauri::Url>().ok())
                .is_some_and(|cur| {
                    cur.scheme() == parsed.scheme()
                        && cur.host_str() == parsed.host_str()
                        && cur.path() == parsed.path()
                        && cur.query() != parsed.query()
                });
            if same_doc_query_change {
                let js = format!(
                    "window.location.replace({})",
                    serde_json::to_string(parsed.as_str())
                        .unwrap_or_else(|_| "\"about:blank\"".to_string())
                );
                wv.eval(&js).map_err(|e| e.to_string())?;
            } else {
                wv.navigate(parsed.clone()).map_err(|e| e.to_string())?;
            }
            if let Ok(mut map) = EMBED_TABS.lock() {
                if let Some(rec) = map.get_mut(&key) {
                    rec.url = parsed.to_string();
                }
            }
            if let Ok(mut g) = EMBED_URL.lock() {
                *g = Some(parsed.to_string());
            }
        }
        None => crate::emit_log(
            &app,
            "BROWSER",
            "warn",
            &format!("embed[{key}] navigate: no webview"),
        ),
    }
    Ok(())
}

#[tauri::command]
pub fn browser_embed_zoom(
    app: AppHandle,
    zoom: f64,
    tab_id: Option<String>,
) -> Result<(), String> {
    if let Some(raw) = tab_id.as_deref().filter(|s| !s.trim().is_empty()) {
        let label = embed_label_for_tab(&sanitize_embed_tab_key(Some(raw)));
        if let Some(wv) = app.get_webview(&label) {
            embed_pin_zoom(&app, &wv, zoom);
        }
        return Ok(());
    }
    let labels: Vec<String> = EMBED_TABS
        .lock()
        .ok()
        .map(|m| m.values().map(|r| r.label.clone()).collect())
        .unwrap_or_else(|| vec![EMBED_LABEL.to_string()]);
    for lbl in labels {
        if let Some(wv) = app.get_webview(&lbl) {
            embed_pin_zoom(&app, &wv, zoom);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn browser_embed_visible(
    app: AppHandle,
    visible: bool,
    tab_id: Option<String>,
) -> Result<(), String> {
    if let Some(raw) = tab_id.as_deref().filter(|s| !s.trim().is_empty()) {
        let key = sanitize_embed_tab_key(Some(raw));
        let label = embed_label_for_tab(&key);
        if visible {
            let mut other_labels = Vec::new();
            let mut active_mode_url = None;
            let seq = EMBED_TAB_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Ok(mut map) = EMBED_TABS.lock() {
                for (k, rec) in map.iter_mut() {
                    if k == &key {
                        rec.seq = seq;
                        active_mode_url = Some((rec.mode.clone(), rec.url.clone()));
                    } else {
                        other_labels.push(rec.label.clone());
                    }
                }
            }
            if key == "default" {
                for other_lbl in other_labels {
                    if let Some(wv) = app.get_webview(&other_lbl) {
                        let _ = wv.hide();
                    }
                }
            }
            if let Ok(mut g) = EMBED_ACTIVE_KEY.lock() {
                *g = Some(key);
            }
            if let Some((m, u)) = active_mode_url {
                if let Ok(parsed) = u.parse::<tauri::Url>() {
                    crate::tor::set_embed_domain(parsed.host_str());
                }
                if let Ok(mut g) = EMBED_MODE.lock() {
                    *g = Some(m);
                }
                if let Ok(mut g) = EMBED_URL.lock() {
                    *g = Some(u);
                }
            }
            if let Some(wv) = app.get_webview(&label) {
                wv.show().map_err(|e| e.to_string())?;
            }
        } else if let Some(wv) = app.get_webview(&label) {
            wv.hide().map_err(|e| e.to_string())?;
        }
        return Ok(());
    }

    if !visible {
        let mut labels: Vec<String> = EMBED_TABS
            .lock()
            .ok()
            .map(|m| m.values().map(|r| r.label.clone()).collect())
            .unwrap_or_default();
        if !labels.iter().any(|l| l == EMBED_LABEL) {
            labels.push(EMBED_LABEL.to_string());
        }
        for lbl in labels {
            if let Some(wv) = app.get_webview(&lbl) {
                let _ = wv.hide();
            }
        }
    } else {
        let active_key = resolve_active_or_given_tab_key(None);
        let label = embed_label_for_tab(&active_key);
        if let Some(wv) = app.get_webview(&label) {
            wv.show().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn browser_embed_close(app: AppHandle, tab_id: Option<String>) -> Result<(), String> {
    if let Some(raw) = tab_id.as_deref().filter(|s| !s.trim().is_empty()) {
        let key = sanitize_embed_tab_key(Some(raw));
        let label = embed_label_for_tab(&key);
        if let Some(wv) = app.get_webview(&label) {
            let _ = wv.close();
        }
        let empty = if let Ok(mut map) = EMBED_TABS.lock() {
            map.remove(&key);
            map.is_empty()
        } else {
            false
        };
        crate::tor::clear_embed_tab_domain(&key);
        #[cfg(target_os = "windows")]
        crate::tor::stop_webview_listener(&format!("browser-embed:{key}"));
        if empty {
            crate::tor::stop_all_embed_webview_listeners();
            if let Ok(mut g) = EMBED_ACTIVE_KEY.lock() {
                *g = None;
            }
            if let Ok(mut g) = EMBED_MODE.lock() {
                *g = None;
            }
            if let Ok(mut g) = EMBED_URL.lock() {
                *g = None;
            }
        }
        return Ok(());
    }

    let mut labels: Vec<String> = if let Ok(mut map) = EMBED_TABS.lock() {
        let out = map.values().map(|r| r.label.clone()).collect();
        map.clear();
        out
    } else {
        Vec::new()
    };
    if !labels.iter().any(|l| l == EMBED_LABEL) {
        labels.push(EMBED_LABEL.to_string());
    }
    for lbl in labels {
        if let Some(wv) = app.get_webview(&lbl) {
            let _ = wv.close();
        }
    }
    crate::tor::stop_all_embed_webview_listeners();
    if let Ok(mut g) = EMBED_ACTIVE_KEY.lock() {
        *g = None;
    }
    if let Ok(mut g) = EMBED_MODE.lock() {
        *g = None;
    }
    if let Ok(mut g) = EMBED_URL.lock() {
        *g = None;
    }
    Ok(())
}

/// Navigate the embedded Browser's in-page session history (`"back"`, `"forward"`, or `"reload"`).
#[tauri::command]
pub async fn browser_embed_history(
    app: AppHandle,
    direction: Option<String>,
    action: Option<String>,
    tab_id: Option<String>,
) -> Result<bool, String> {
    let dir = direction
        .or(action)
        .ok_or_else(|| "missing history direction".to_string())?;
    if !matches!(dir.as_str(), "back" | "forward" | "reload") {
        return Err("unknown history direction".into());
    }
    let key = resolve_active_or_given_tab_key(tab_id.as_deref());
    let label = embed_label_for_tab(&key);
    let mode = crate::wallet::scanner::read_routing_mode(&app);
    if mode == "tor" && crate::tor::socks_port() == 0 {
        return Err("Tor is still connecting — try again in a moment.".into());
    }
    let created_opt = EMBED_TABS
        .lock()
        .ok()
        .and_then(|m| m.get(&key).map(|r| r.mode.clone()))
        .or_else(|| EMBED_MODE.lock().ok().and_then(|g| g.clone()));
    if let Some(created) = created_opt {
        if created != mode {
            return Err(
                "Routing mode changed since this page was opened — reopen the browser to apply it."
                    .into(),
            );
        }
    }
    let Some(wv) = app.get_webview(&label) else {
        return Ok(false);
    };
    if dir == "reload" {
        wv.eval("location.reload()").map_err(|e| e.to_string())?;
        return Ok(true);
    }
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let go_back = dir == "back";
        if wv
            .with_webview(move |pw| {
                let view = unsafe { &*(pw.inner() as *const objc2_web_kit::WKWebView) };
                let moved = unsafe {
                    if go_back {
                        if view.canGoBack() {
                            let _ = view.goBack();
                            true
                        } else {
                            false
                        }
                    } else if view.canGoForward() {
                        let _ = view.goForward();
                        true
                    } else {
                        false
                    }
                };
                let _ = tx.send(moved);
            })
            .is_ok()
        {
            if let Ok(moved) = rx.recv_timeout(Duration::from_secs(2)) {
                return Ok(moved);
            }
        }
        Ok(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let js = if dir == "back" {
            "history.back()"
        } else {
            "history.forward()"
        };
        wv.eval(js).map_err(|e| e.to_string())?;
        Ok(true)
    }
}

#[tauri::command]
pub fn browser_embed_deliver_xmr402(
    app: AppHandle,
    txid: String,
    proof: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let label = embed_label_for_tab(&resolve_active_or_given_tab_key(tab_id.as_deref()));
    match app.get_webview(&label) {
        Some(wv) => {
            let detail = serde_json::json!({ "txid": txid, "proof": proof });
            let js = format!(
                "window.dispatchEvent(new CustomEvent('xmr402:proof', {{ detail: {} }}))",
                serde_json::to_string(&detail).map_err(|e| e.to_string())?
            );
            wv.eval(&js).map_err(|e| e.to_string())?;
            crate::emit_log(
                &app,
                "BROWSER",
                "info",
                "xmr402 proof delivered in-page to embed",
            );
            Ok(())
        }
        None => Err("no embed webview".to_string()),
    }
}

/// Configure the MV3 WebExtension content-script bundle & native context menu items injected into
/// `ros-embed*` Browser tabs at `document_start`. Callable strictly from trusted RipleyOS views.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn browser_embed_ext_configure(
    webview: tauri::Webview,
    enabled: bool,
    manifest_json: Option<String>,
    ext_base_url: Option<String>,
    x_main_script: Option<String>,
    isolated_script: Option<String>,
    content_css: Option<String>,
    context_menus_json: Option<String>,
) -> Result<bool, String> {
    let url = webview.url().map_err(|e| e.to_string())?;
    if !crate::commands::xapp::bridge_reply_caller_ok(webview.label(), &url) {
        return Err("not allowed".into());
    }
    let mut cfg = EMBED_EXT_CONFIG
        .lock()
        .map_err(|_| "extension state unavailable".to_string())?;
    cfg.enabled = enabled;
    if let Some(m) = manifest_json {
        if m.len() > 64 * 1024 {
            return Err("manifest too large".into());
        }
        cfg.manifest_json = m;
    }
    if let Some(b) = ext_base_url {
        if b.len() > 1024 {
            return Err("ext_base_url too large".into());
        }
        cfg.ext_base_url = b;
    }
    if let Some(xm) = x_main_script {
        if xm.len() > EXT_SCRIPT_MAX_BYTES {
            return Err("x_main_script too large".into());
        }
        cfg.x_main_script = xm;
    }
    if let Some(iso) = isolated_script {
        if iso.len() > EXT_SCRIPT_MAX_BYTES {
            return Err("isolated_script too large".into());
        }
        cfg.isolated_script = iso;
    }
    if let Some(css) = content_css {
        if css.len() > 512 * 1024 {
            return Err("content_css too large".into());
        }
        cfg.content_css = css;
    }
    if let Some(menus_raw) = context_menus_json {
        if menus_raw.len() > 32 * 1024 {
            return Err("context_menus_json too large".into());
        }
        let parsed: Vec<EmbedExtMenuItem> =
            serde_json::from_str(&menus_raw).map_err(|e| format!("bad context menus: {e}"))?;
        cfg.context_menus = parsed.into_iter().take(16).collect();
    }
    Ok(true)
}

/// Deliver an MV3 extension message/reply from RipleyOS's Extension Host into the target tab's
/// isolated-world content-script closure via its per-tab secret event channel.
#[tauri::command]
pub fn browser_embed_ext_send(
    app: AppHandle,
    webview: tauri::Webview,
    tab_id: Option<String>,
    message: String,
) -> Result<bool, String> {
    let url = webview.url().map_err(|e| e.to_string())?;
    if !crate::commands::xapp::bridge_reply_caller_ok(webview.label(), &url) {
        return Err("not allowed".into());
    }
    if message.len() > EXT_SEND_MAX_BYTES {
        return Err("extension message too large".into());
    }
    let _: serde_json::Value =
        serde_json::from_str(&message).map_err(|_| "message is not valid JSON".to_string())?;
    let tab_key = resolve_active_or_given_tab_key(tab_id.as_deref());
    let rec = EMBED_TABS
        .lock()
        .ok()
        .and_then(|m| m.get(&tab_key).cloned())
        .ok_or_else(|| "unknown embed tab".to_string())?;
    let Some(wv) = app.get_webview(&rec.label) else {
        return Ok(false);
    };
    let ev_name_lit = serde_json::to_string(&format!("__ripley_ext_{}", rec.ext_channel))
        .map_err(|e| e.to_string())?;
    let tok_lit = serde_json::to_string(&rec.ext_secret).map_err(|e| e.to_string())?;
    let msg_lit = serde_json::to_string(&message).map_err(|e| e.to_string())?;
    let js = format!(
        "window.dispatchEvent(new CustomEvent({ev_name_lit},{{detail:{{token:{tok_lit},msg:JSON.parse({msg_lit})}}}}))"
    );
    wv.eval(&js).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Stop an in-flight navigation inside the active or specified tab webview (`window.stop()`).
#[tauri::command]
pub fn browser_embed_stop(app: AppHandle, tab_id: Option<String>) -> Result<(), String> {
    let label = embed_label_for_tab(&resolve_active_or_given_tab_key(tab_id.as_deref()));
    if let Some(wv) = app.get_webview(&label) {
        wv.eval("window.stop()").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Highlight and jump to matches inside the active or specified tab webview (`window.find`).
#[tauri::command]
pub fn browser_embed_find(
    app: AppHandle,
    query: String,
    backwards: Option<bool>,
    tab_id: Option<String>,
) -> Result<(), String> {
    let label = embed_label_for_tab(&resolve_active_or_given_tab_key(tab_id.as_deref()));
    if let Some(wv) = app.get_webview(&label) {
        let js = if query.is_empty() {
            "try{var s=window.getSelection&&window.getSelection();if(s)s.removeAllRanges();}catch(_){}".to_string()
        } else {
            let q_json = serde_json::to_string(&query).map_err(|e| e.to_string())?;
            let back = backwards.unwrap_or(false);
            format!(
                "try{{window.find({q_json},false,{back},true,false,false,false);}}catch(_){{}}"
            )
        };
        wv.eval(&js).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Wipe cookies, cache, IndexedDB, and site storage for the Browser's isolated webview data store.
#[tauri::command]
pub async fn browser_embed_clear_data(app: AppHandle) -> Result<(), String> {
    let mut labels: Vec<String> = if let Ok(mut map) = EMBED_TABS.lock() {
        let out = map.values().map(|r| r.label.clone()).collect();
        map.clear();
        out
    } else {
        Vec::new()
    };
    if !labels.iter().any(|l| l == EMBED_LABEL) {
        labels.push(EMBED_LABEL.to_string());
    }
    for lbl in labels {
        if let Some(wv) = app.get_webview(&lbl) {
            let _ = wv.clear_all_browsing_data();
            let _ = wv.close();
        }
    }
    crate::tor::stop_webview_listener("browser-embed");
    if let Ok(mut g) = EMBED_ACTIVE_KEY.lock() {
        *g = None;
    }
    if let Ok(mut g) = EMBED_MODE.lock() {
        *g = None;
    }
    if let Ok(mut g) = EMBED_URL.lock() {
        *g = None;
    }
    #[cfg(target_os = "macos")]
    if !crate::paths::is_portable() && macos_has_custom_datastore() {
        let _ = app.run_on_main_thread(|| {
            use block2::RcBlock;
            use objc2_foundation::{NSError, NSUUID};
            use objc2_web_kit::WKWebsiteDataStore;
            let Some(mtm) = objc2::MainThreadMarker::new() else {
                return;
            };
            let uuid = NSUUID::from_bytes(BROWSER_STORE_ID);
            let done = RcBlock::new(|_err: *mut NSError| {});
            unsafe {
                WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(
                    &uuid, &done, mtm,
                );
            }
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let dir = crate::paths::webview_dir("browser-embed")
            .or_else(|| crate::paths::data_dir(&app).ok().map(|d| d.join("browser-embed-webview")));
        if let Some(d) = dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    Ok(())
}

/// Compare two dotted versions numerically (ignoring any -prerelease/+build
/// suffix). Returns true if `a` is strictly newer than `b`.
fn version_gt(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.split(['-', '+'])
            .next()
            .unwrap_or("")
            .trim_start_matches('v')
            .split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (va, vb) = (parse(a), parse(b));
    for i in 0..va.len().max(vb.len()) {
        let x = va.get(i).copied().unwrap_or(0);
        let y = vb.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

    #[cfg(test)]
mod tests {
    use super::{
        decode_fetch_body, embed_label_for_tab, embed_navigation_route, embed_new_window_route,
        embed_proxy_scope_for_tab, is_onion, normalize_socks5h_proxy, parse_embed_title_signal,
        resolve_browser_proxy, resolve_fetch_route, rewrite_kyc_api_to_onion,
        sanitize_download_filename, sanitize_embed_tab_key, target_matches_configured_origin,
        unique_download_path, validate_agent_web_url, validate_non_onion_host, version_gt,
        EmbedNav, EmbedTitleSignal, RosFetchReq, KYC_API_ONION,
    };

    #[test]
    fn shared_datastore_platforms_use_single_browser_embed_proxy_listener() {
        let sc1 = embed_proxy_scope_for_tab("tab-alpha");
        let sc2 = embed_proxy_scope_for_tab("tab-beta");
        #[cfg(target_os = "windows")]
        {
            assert_eq!(sc1, "browser-embed:tab-alpha");
            assert_eq!(sc2, "browser-embed:tab-beta");
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(sc1, "browser-embed");
            assert_eq!(sc2, "browser-embed");
        }
    }

    #[test]
    fn custom_socks_mode_routes_onion_through_custom_not_embedded_tor() {
        // Ticket #8175618389 (Qubes/Whonix): custom SOCKS5h resolves .onion remotely.
        // Forcing embedded arti would fail with Tor-over-Tor.
        assert_eq!(
            resolve_fetch_route("custom", "http://rosriprqvi346zjxaxdxfhntf7l2gdba45ou2skk24waewizo3fttdqd.onion/ota/manifest.json"),
            "custom"
        );
        assert_eq!(resolve_fetch_route("custom", "https://example.com"), "custom");
        assert_eq!(resolve_fetch_route("clearnet", "http://abcdefghij.onion/api"), "tor");
        assert_eq!(resolve_fetch_route("clearnet", "https://example.com"), "clearnet");
        assert_eq!(resolve_fetch_route("tor", "https://example.com"), "tor");
    }

    #[test]
    fn normalizes_bare_custom_proxy_to_socks5h() {
        assert_eq!(normalize_socks5h_proxy("10.152.152.10:9050"), "socks5h://10.152.152.10:9050");
        assert_eq!(normalize_socks5h_proxy("socks5://10.152.152.10:9050"), "socks5h://10.152.152.10:9050");
        assert_eq!(normalize_socks5h_proxy("socks5h://10.152.152.10:9050"), "socks5h://10.152.152.10:9050");
        assert_eq!(normalize_socks5h_proxy("http://127.0.0.1:8118"), "http://127.0.0.1:8118");
    }

    #[test]
    fn detects_onion_case_insensitively() {
        assert!(is_onion("http://abcdefghij.onion/api"));
        assert!(is_onion("http://ABCDEFGHIJ.ONION/api")); // uppercase must not slip past
        assert!(is_onion("https://Mixed.OnIoN"));
        assert!(!is_onion("https://api.kyc.rip/v1/stats"));
        // A .onion only in the path/query must NOT force Tor.
        assert!(!is_onion("https://example.com/?ref=foo.onion"));
    }

    #[test]
    fn compares_versions() {
        assert!(version_gt("2.1.0", "2.0.0"));
        assert!(version_gt("2.0.1", "2.0.0"));
        assert!(version_gt("v2.0.0", "1.9.9"));
        assert!(!version_gt("2.0.0", "2.0.0"));
        assert!(!version_gt("2.0.0", "2.0.1"));
        assert!(version_gt("2.1.0-beta", "2.0.0"));
        assert!(!version_gt("2.0.0-beta", "2.0.0")); // prerelease suffix ignored
    }

    #[test]
    fn web_read_accepts_only_public_standard_web_urls() {
        assert!(validate_agent_web_url("https://example.com/article?q=1").is_ok());
        assert!(validate_agent_web_url("http://example.com/").is_ok());
        assert!(validate_agent_web_url("http://exampleonionaddress.onion/").is_ok());

        for blocked in [
            "file:///etc/passwd",
            "ftp://example.com/file",
            "http://localhost/admin",
            "http://service.local/",
            "http://10.0.0.1/",
            "http://172.16.1.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://198.18.0.99/",
            "http://127.0.0.1/",
            "http://2130706433/",
            "http://[::1]/",
            "http://[fc00::1]/",
            "https://user:secret@example.com/",
            "https://example.com:8443/",
        ] {
            assert!(
                validate_agent_web_url(blocked).is_err(),
                "{blocked} should be blocked"
            );
        }
    }

    #[test]
    fn embed_forwards_ripleys_own_links_to_the_os_router() {
        let u = |s: &str| s.parse::<tauri::Url>().unwrap();
        // An App Link to our own origin is an OS navigation, not a page (never a second
        // copy of the OS rendered inside the embed).
        assert_eq!(
            embed_navigation_route(&u("https://app.ros.rip/nostr/note/nevent1q")),
            EmbedNav::Forward("DEEP_LINK")
        );
        assert_eq!(
            embed_navigation_route(&u("http://APP.ros.rip/?app=exchange&from=btc")),
            EmbedNav::Forward("DEEP_LINK")
        );
        // Wallet / deep-link schemes go to the Browser's URI router (opener page included).
        for raw in [
            "monero:4abc?tx_amount=1",
            "bitcoin:bc1qexample?amount=1",
            "solana:4abc",
            "ethereum:0xabc@1",
            "xmr402://abcdef",
            "ripley://solo/nostr",
            "ripley://sign?v=1",
            "monero-signin:?v=1",
        ] {
            assert_eq!(
                embed_navigation_route(&u(raw)),
                EmbedNav::Forward("BROWSER_URI"),
                "{raw}"
            );
        }
        // Ordinary pages still load — and a lookalike host is not our origin.
        assert_eq!(embed_navigation_route(&u("https://example.org/a")), EmbedNav::Load);
        assert_eq!(
            embed_navigation_route(&u("https://app.ros.rip.evil.example/")),
            EmbedNav::Load
        );
        // Local schemes stay refused.
        assert_eq!(
            embed_navigation_route(&u("ros://local/index.html")),
            EmbedNav::Refuse
        );
    }

    #[test]
    fn embed_new_window_routes_http_to_new_tab_and_refuses_non_web_schemes() {
        let u = |s: &str| -> tauri::Url { s.parse().unwrap() };
        assert_eq!(
            embed_new_window_route(&u("https://app.ros.rip/nostr")),
            Some("DEEP_LINK")
        );
        assert_eq!(
            embed_new_window_route(&u("https://docs.getmonero.org/")),
            Some("BROWSER_NEW_TAB")
        );
        assert_eq!(
            embed_new_window_route(&u("http://example.onion/")),
            Some("BROWSER_NEW_TAB")
        );
        for bad in [
            "monero:4abc?tx_amount=1",
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///etc/passwd",
            "ros://local/index.html",
            "about:blank",
        ] {
            assert_eq!(embed_new_window_route(&u(bad)), None, "{bad}");
        }
    }

    #[test]
    fn embed_title_signal_requires_matching_nonce_and_strips_zwsp() {
        let nonce = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_embed_title_signal(
                &format!("\u{2063}RCTX:{nonce}:{{\"link\":\"https://a.example/\"}}"),
                nonce
            ),
            EmbedTitleSignal::ContextMenu("{\"link\":\"https://a.example/\"}".into())
        );
        assert_eq!(
            parse_embed_title_signal("\u{2063}RCTX:wrong:{}", nonce),
            EmbedTitleSignal::Ignore
        );
        assert_eq!(
            parse_embed_title_signal(
                &format!("\u{2063}RNEWTAB:{nonce}:https://getmonero.org/"),
                nonce
            ),
            EmbedTitleSignal::NewTab("https://getmonero.org/".into())
        );
        assert_eq!(
            parse_embed_title_signal("Monero Docs\u{200b}", nonce),
            EmbedTitleSignal::Title("Monero Docs".into())
        );
        assert_eq!(
            parse_embed_title_signal(
                &format!(
                    "\u{2063}RSPA:{nonce}:{{\"url\":\"https://getmonero.org/resources/\",\"title\":\"Resources\"}}"
                ),
                nonce
            ),
            EmbedTitleSignal::Spa {
                url: "https://getmonero.org/resources/".into(),
                title: "Resources".into()
            }
        );
        assert_eq!(
            parse_embed_title_signal(
                &format!("\u{2063}RURI:{nonce}:monero:888tNk?tx_amount=0.1"),
                nonce
            ),
            EmbedTitleSignal::Uri("monero:888tNk?tx_amount=0.1".into())
        );
        assert_eq!(
            parse_embed_title_signal(
                &format!("\u{2063}RURI:{nonce}:javascript:alert(1)"),
                nonce
            ),
            EmbedTitleSignal::Ignore
        );
        assert_eq!(
            parse_embed_title_signal(
                &format!("\u{2063}REXT:{nonce}:{{\"kind\":\"rpc\",\"reqId\":\"r1\"}}"),
                nonce
            ),
            EmbedTitleSignal::Ext("{\"kind\":\"rpc\",\"reqId\":\"r1\"}".into())
        );
        assert_eq!(
            parse_embed_title_signal(
                &format!("\u{2063}REXTC:{nonce}:c7:0/2:hello-"),
                nonce
            ),
            EmbedTitleSignal::ExtChunk {
                id: "c7".into(),
                idx: 0,
                total: 2,
                data: "hello-".into(),
            }
        );
        assert_eq!(super::reassemble_ext_chunk("t1", "c7", 0, 2, "hello-".into()), None);
        assert_eq!(
            super::reassemble_ext_chunk("t1", "c7", 1, 2, "world".into()),
            Some("hello-world".into())
        );
        assert_eq!(sanitize_embed_tab_key(None), "default");
        assert_eq!(sanitize_embed_tab_key(Some("btab-12_a")), "btab-12_a");
        assert_eq!(sanitize_embed_tab_key(Some("../evil/..")), "evil");
        assert_eq!(embed_label_for_tab("default"), "ros-embed");
        assert_eq!(embed_label_for_tab("btab-1"), "ros-embed-btab-1");
        // Page title mutations prepending unread badges during an REXT signal must never leak as a clean Title.
        assert_eq!(
            parse_embed_title_signal(
                &format!("(44) \u{2063}REXT:{nonce}:{{\"kind\":\"rpc\"}}"),
                nonce
            ),
            EmbedTitleSignal::Ignore
        );
        // Synchronous `ripley-embed-sig:<nonce>:<kind>:<percent-encoded>` navigation signals:
        let u = |s: &str| s.parse::<tauri::Url>().unwrap();
        assert_eq!(
            super::parse_embed_nav_signal(
                &u(&format!(
                    "ripley-embed-sig:{nonce}:RNEWTAB:https%3A%2F%2Fsageswap.io%2F%3Futm_source%3Dxmr.club"
                )),
                nonce
            ),
            Some(EmbedTitleSignal::NewTab(
                "https://sageswap.io/?utm_source=xmr.club".into()
            ))
        );
        assert_eq!(
            super::parse_embed_nav_signal(
                &u("ripley-embed-sig:wrong:RNEWTAB:https%3A%2F%2Fsageswap.io%2F"),
                nonce
            ),
            None
        );
        assert_eq!(
            super::parse_embed_nav_signal(
                &u(&format!("ripley-embed-sig:{nonce}:RURI:monero%3A888tNk%3Ftx_amount%3D0.5")),
                nonce
            ),
            Some(EmbedTitleSignal::Uri("monero:888tNk?tx_amount=0.5".into()))
        );
        assert_eq!(
            super::parse_embed_nav_signal(
                &u(&format!("ripley-embed-sig:{nonce}:RKEY:close-tab")),
                nonce
            ),
            Some(EmbedTitleSignal::Shortcut("close-tab".into()))
        );
    }

    #[test]
    fn download_filename_sanitizes_traversal_and_never_clobbers() {
        let url: tauri::Url = "https://example.org/files/report.pdf?x=1".parse().unwrap();
        assert_eq!(
            sanitize_download_filename(std::path::Path::new("../../.bashrc"), &url),
            "bashrc"
        );
        assert_eq!(
            sanitize_download_filename(std::path::Path::new("CON.txt"), &url),
            "_CON.txt"
        );
        assert_eq!(
            sanitize_download_filename(std::path::Path::new(""), &url),
            "report.pdf"
        );
        let tmp = std::env::temp_dir().join(format!("ros-dl-test-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&tmp).unwrap();
        let p1 = unique_download_path(&tmp, "wallet.pdf");
        std::fs::write(&p1, b"1").unwrap();
        let p2 = unique_download_path(&tmp, "wallet.pdf");
        assert_eq!(p2.file_name().unwrap().to_str().unwrap(), "wallet (1).pdf");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn browser_proxy_refuses_unknown_modes_and_empty_custom_proxy() {
        let url: tauri::Url = "https://example.com/".parse().unwrap();
        assert!(resolve_browser_proxy(&url, &Some("torOverVpn".into()), &None).is_err());
        assert!(resolve_browser_proxy(&url, &Some("custom".into()), &Some(" ".into())).is_err());
        assert_eq!(
            resolve_browser_proxy(&url, &Some("clearnet".into()), &None).unwrap(),
            None
        );
    }

    #[test]
    fn onion_targets_allowed_in_custom_socks5_and_refused_in_clearnet_or_http_proxy() {
        let onion: tauri::Url = "http://exampleexample.onion/".parse().unwrap();
        // Custom mode with valid SOCKS5 / SOCKS5h proxy MUST allow .onion (Whonix / Orbot).
        assert_eq!(
            resolve_browser_proxy(&onion, &Some("custom".into()), &Some("127.0.0.1:9050".into()))
                .unwrap()
                .unwrap()
                .as_str(),
            "socks5://127.0.0.1:9050"
        );
        assert_eq!(
            resolve_browser_proxy(
                &onion,
                &Some("custom".into()),
                &Some("socks5h://10.152.152.10:9050".into())
            )
            .unwrap()
            .unwrap()
            .as_str(),
            "socks5://10.152.152.10:9050"
        );
        // Refused when custom proxy is empty or HTTP (not SOCKS5), or in clearnet/unknown mode.
        assert!(resolve_browser_proxy(&onion, &Some("custom".into()), &Some("".into())).is_err());
        assert!(resolve_browser_proxy(
            &onion,
            &Some("custom".into()),
            &Some("http://127.0.0.1:8118".into())
        )
        .is_err());
        for mode in [None, Some("clearnet".into()), Some("future".into())] {
            assert!(
                resolve_browser_proxy(&onion, &mode, &Some("127.0.0.1:9050".into())).is_err()
            );
        }
    }

    #[test]
    fn authority_anchored_kyc_api_onion_rewrite_never_corrupts_lookalikes_or_queries() {
        assert_eq!(
            rewrite_kyc_api_to_onion("https://api.kyc.rip/v2/exchange/create?ref=https://api.kyc.rip/foo#s"),
            format!("http://{KYC_API_ONION}/api/v2/exchange/create?ref=https://api.kyc.rip/foo#s")
        );
        // Attacker lookalike host & embedded query param on third-party URL must NEVER be rewritten.
        assert_eq!(
            rewrite_kyc_api_to_onion("https://api.kyc.rip.attacker.tld/v1/stats"),
            "https://api.kyc.rip.attacker.tld/v1/stats"
        );
        assert_eq!(
            rewrite_kyc_api_to_onion("https://evil.example/cb?u=https://api.kyc.rip/v1"),
            "https://evil.example/cb?u=https://api.kyc.rip/v1"
        );
        // Non-https or non-default port must not be rewritten.
        assert_eq!(
            rewrite_kyc_api_to_onion("http://api.kyc.rip/v1/stats"),
            "http://api.kyc.rip/v1/stats"
        );
        assert_eq!(
            rewrite_kyc_api_to_onion("https://api.kyc.rip:8443/v1/stats"),
            "https://api.kyc.rip:8443/v1/stats"
        );
    }

    #[test]
    fn decode_fetch_body_handles_binary_base64_and_rejects_malformed() {
        let raw = vec![0x00, 0xff, 0x89, b'P', b'N', b'G'];
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &raw);
        let req = RosFetchReq {
            url: "https://example.com/upload".into(),
            method: Some("POST".into()),
            headers: None,
            body: Some("ignored when bodyBase64 present".into()),
            body_base64: Some(b64),
        };
        assert_eq!(decode_fetch_body(&req).unwrap(), raw);

        let bad = RosFetchReq {
            url: "https://example.com/upload".into(),
            method: Some("POST".into()),
            headers: None,
            body: None,
            body_base64: Some("not valid base64!!!".into()),
        };
        assert_eq!(decode_fetch_body(&bad).unwrap_err(), "Invalid bodyBase64");
    }

    #[test]
    fn ssrf_guard_blocks_ipv6_brackets_trailing_dot_localhost_and_allows_esplora_origin() {
        let u = |s: &str| s.parse::<tauri::Url>().unwrap();
        for blocked in [
            "http://127.0.0.1/api",
            "http://192.168.0.245:8899/api",
            "http://[::1]/api",
            "http://[fc00::1]/api",
            "http://[fe80::1]/api",
            "http://[::ffff:127.0.0.1]/api",
            "http://localhost./admin",
            "http://umbrel.local./api",
        ] {
            assert!(
                validate_non_onion_host(&u(blocked)).is_err(),
                "{blocked} must be blocked"
            );
        }
        assert!(validate_non_onion_host(&u("https://mempool.space/api")).is_ok());
        assert!(target_matches_configured_origin(
            &u("http://192.168.0.245:8899/api/blocks/tip/height"),
            "http://192.168.0.245:8899/api"
        ));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// OpenAlias resolution (RFC 8484 binary DoH, DNSSEC-gated)
//
// Resolve a human-readable OpenAlias name (FQDN `donate.getmonero.org` or
// email-form `donate@getmonero.org`) to a crypto address via a DNS TXT
// `oa1:<ticker>` record. The lookup goes over the SAME Tor/SOCKS/clearnet routing
// as every other outbound request (no clearnet DNS leak in Tor mode), and we
// FAIL CLOSED unless the resolver reports DNSSEC-authenticated data (AD bit).
// For XMR the resolved address is re-validated natively before it's returned.
// ─────────────────────────────────────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct OpenAliasResult {
    pub address: String,
    #[serde(rename = "recipientName")]
    pub recipient_name: Option<String>,
    #[serde(rename = "txDescription")]
    pub tx_description: Option<String>,
    /// Always true — a result is only returned when the resolver's AD bit is set.
    pub dnssec: bool,
    pub ticker: String,
}

/// Normalize a user-entered OpenAlias name into a bare FQDN. Email-form
/// (`local@domain`) collapses to `local.domain`; lowercased; trailing dot
/// stripped. Rejects whitespace and non-FQDN inputs (a bare `@handle` has no
/// dot after normalization → rejected, which lets the caller fall back to the
/// xmr.bio `@handle` resolver).
fn normalize_openalias_name(name: &str) -> Result<String, String> {
    let mut s = name.trim().to_lowercase();
    if s.is_empty() {
        return Err("empty OpenAlias name".into());
    }
    if s.chars().any(|c| c.is_whitespace()) {
        return Err("OpenAlias name must not contain whitespace".into());
    }
    if s.matches('@').count() > 1 {
        return Err("invalid OpenAlias name".into());
    }
    if let Some(at) = s.find('@') {
        s.replace_range(at..=at, ".");
    }
    let s = s.trim_end_matches('.').to_string();
    // Require ≥2 non-empty labels — rejects bare handles (`alice`, `@alice`) and
    // malformed names with empty labels (`foo..bar`, leading `.`), so a bare
    // `@handle` falls through to the xmr.bio resolver.
    let labels: Vec<&str> = s.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty()) {
        return Err("not a fully-qualified OpenAlias name (needs a domain)".into());
    }
    Ok(s)
}

/// True when `record` is an `oa1:<ticker>` record. The ticker is the first
/// whitespace-delimited token after the `oa1:` prefix, so `oa1:xmrig …` does NOT
/// match ticker `xmr`.
fn oa1_ticker_matches(record: &str, ticker: &str) -> bool {
    record
        .trim_start()
        .strip_prefix("oa1:")
        .and_then(|rest| rest.split_whitespace().next())
        .map(|tk| tk.eq_ignore_ascii_case(ticker))
        .unwrap_or(false)
}

/// Extract an OpenAlias `key=value;` field. Values may contain spaces
/// (e.g. recipient_name) and are terminated by `;`.
fn oa1_field(record: &str, key: &str) -> Option<String> {
    let rest = record.trim_start().strip_prefix("oa1:")?;
    // Skip the ticker token; fields begin at the first whitespace.
    let after_ticker = match rest.find(char::is_whitespace) {
        Some(i) => &rest[i..],
        None => return None,
    };
    let needle = format!("{key}=");
    for seg in after_ticker.split(';') {
        let seg = seg.trim();
        if let Some(v) = seg.strip_prefix(&needle) {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// Pick the single `oa1:<ticker>` record from the TXT set. Rejects when none
/// match, or when multiple records advertise DIFFERENT recipient_address values
/// (ambiguous → could silently misroute); identical duplicates are accepted.
fn select_oa1_record(txts: &[String], ticker: &str) -> Result<String, String> {
    let matches: Vec<&String> = txts
        .iter()
        .filter(|t| oa1_ticker_matches(t, ticker))
        .collect();
    if matches.is_empty() {
        return Err(format!("no OpenAlias oa1:{ticker} record found"));
    }
    let first_addr = oa1_field(matches[0], "recipient_address");
    if matches
        .iter()
        .any(|t| oa1_field(t, "recipient_address") != first_addr)
    {
        return Err("ambiguous OpenAlias: multiple records with different addresses".into());
    }
    Ok(matches[0].clone())
}

/// Parse a validated `oa1:<ticker>` record into (address, recipient_name?, tx_description?).
fn parse_oa1_record(record: &str) -> Result<(String, Option<String>, Option<String>), String> {
    let address = oa1_field(record, "recipient_address")
        .filter(|s| !s.is_empty())
        .ok_or("OpenAlias record missing recipient_address")?;
    let recipient_name = oa1_field(record, "recipient_name").filter(|s| !s.is_empty());
    let tx_description = oa1_field(record, "tx_description").filter(|s| !s.is_empty());
    Ok((address, recipient_name, tx_description))
}

/// Apply the fail-closed gate to a DoH response and select the oa1 record.
/// Split out from the network path so every rejection branch is unit-testable.
fn evaluate_response(
    noerror: bool,
    authentic: bool,
    truncated: bool,
    txts: &[String],
    ticker: &str,
) -> Result<String, String> {
    if truncated {
        // OpenAlias records fit well under 512 bytes; a TC=1 is anomalous. Reject
        // rather than silently retry over TCP/POST (deliberate v1 non-retry).
        return Err("DNS response was truncated (TC=1)".into());
    }
    if !noerror {
        return Err("DNS lookup failed (non-success response code)".into());
    }
    if !authentic {
        return Err("DNSSEC not validated (AD=0) — the domain's zone must be DNSSEC-signed to resolve securely".into());
    }
    select_oa1_record(txts, ticker)
}

/// Build the base64url-encoded (no padding) DNS query for `?dns=` DoH GET:
/// a single TXT question with the DNSSEC-OK bit set.
fn build_doh_query(fqdn: &str) -> Result<String, String> {
    let name = Name::from_ascii(fqdn).map_err(|e| format!("invalid DNS name: {e}"))?;
    let query = Query::query(name, RecordType::TXT);
    let mut msg = Message::new();
    msg.set_id(0)
        .set_message_type(MessageType::Query)
        .set_op_code(OpCode::Query)
        .set_recursion_desired(true)
        .add_query(query);
    let mut edns = Edns::new();
    edns.set_dnssec_ok(true);
    edns.set_max_payload(1232);
    msg.set_edns(edns);
    let wire = msg
        .to_bytes()
        .map_err(|e| format!("DNS encode failed: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(wire))
}

/// Concatenate each answer's TXT char-strings into whole-record strings.
fn extract_txt_records(msg: &Message) -> Vec<String> {
    msg.answers()
        .iter()
        .filter_map(|rec| match rec.data() {
            Some(RData::TXT(txt)) => {
                let mut s = String::new();
                for chunk in txt.txt_data() {
                    s.push_str(&String::from_utf8_lossy(chunk));
                }
                Some(s)
            }
            _ => None,
        })
        .collect()
}

enum DohError {
    /// The route itself isn't usable (Tor not connected, no proxy set)
    Route(String),
    /// This resolver failed (connect, HTTP, timeout): the next one may work
    Endpoint(String),
}

/// One RFC 8484 GET over the configured route.
async fn doh_get(
    app: &AppHandle,
    mode: &str,
    endpoint: &str,
    query: &str,
) -> Result<Vec<u8>, DohError> {
    let url = format!("{endpoint}?dns={query}");
    let headers: &[(&str, &str)] = &[("Accept", "application/dns-message")];
    match mode {
        "tor" => match app.state::<crate::tor::TorState>().get_fetch_client().await {
            Some(tor) => crate::tor::tor_get_with_headers(&tor, &url, headers)
                .await
                .map_err(DohError::Endpoint),
            None => Err(DohError::Route(
                "Tor is not connected yet (required for OpenAlias resolution)".into(),
            )),
        },
        "custom" => {
            let proxy = crate::wallet::scanner::read_proxy_address(app);
            if proxy.trim().is_empty() {
                return Err(DohError::Route(
                    "Custom routing selected but no proxy address is set".into(),
                ));
            }
            crate::tor::socks_get_with_headers(&proxy, &url, headers)
                .await
                .map_err(DohError::Endpoint)
        }
        _ => {
            static DOH_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
            let client = DOH_CLIENT.get_or_init(|| {
                reqwest::Client::builder()
                    .timeout(Duration::from_secs(15))
                    .user_agent(concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new())
            });
            let resp = client
                .get(&url)
                .header("Accept", "application/dns-message")
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map_err(|e| DohError::Endpoint(e.to_string()))?;
            if !resp.status().is_success() {
                return Err(DohError::Endpoint(format!("HTTP {}", resp.status())));
            }
            Ok(resp
                .bytes()
                .await
                .map_err(|e| DohError::Endpoint(e.to_string()))?
                .to_vec())
        }
    }
}

/// Resolve an OpenAlias name to a crypto address for `ticker`. Routed over the
/// configured transport; DNSSEC-gated; XMR addresses re-validated natively.
#[tauri::command]
pub async fn resolve_openalias(
    app: AppHandle,
    name: String,
    ticker: String,
) -> Result<OpenAliasResult, String> {
    let ticker = ticker.trim().to_lowercase();
    if ticker.is_empty() {
        return Err("ticker is required".into());
    }
    let fqdn = normalize_openalias_name(&name)?;
    let query = build_doh_query(&fqdn)?;
    let mode = crate::wallet::scanner::read_routing_mode(&app);

    // The first resolver that answers with a parseable DNS message decides.
    let mut last_err = String::new();
    let mut answer: Option<Message> = None;
    for endpoint in OPENALIAS_DOH_ENDPOINTS {
        crate::emit_log(
            &app,
            "OPENALIAS",
            "process",
            &format!("resolving \"{fqdn}\" ({ticker}) via {mode} → {endpoint}"),
        );
        match doh_get(&app, &mode, endpoint, &query).await {
            Ok(bytes) => match Message::from_vec(&bytes) {
                Ok(msg) => {
                    crate::emit_log(
                        &app,
                        "OPENALIAS",
                        "info",
                        &format!("DoH response: {} bytes", bytes.len()),
                    );
                    answer = Some(msg);
                    break;
                }
                Err(e) => {
                    last_err = format!(
                        "{endpoint}: unreadable DNS response ({} bytes): {e}",
                        bytes.len()
                    )
                }
            },
            // Tor not up / no proxy set: no resolver can do better — stop here
            Err(DohError::Route(e)) => return Err(e),
            Err(DohError::Endpoint(e)) => last_err = format!("{endpoint}: {e}"),
        }
        crate::emit_log(
            &app,
            "OPENALIAS",
            "warn",
            &format!("{last_err} — trying the next resolver"),
        );
    }
    let msg = answer.ok_or_else(|| format!("no DoH resolver answered ({last_err})"))?;
    let noerror = msg.response_code() == ResponseCode::NoError;
    let txts = extract_txt_records(&msg);
    crate::emit_log(
        &app,
        "OPENALIAS",
        "info",
        &format!(
            "rcode={:?} AD={} TC={} txt_records={}",
            msg.response_code(),
            msg.authentic_data(),
            msg.truncated(),
            txts.len()
        ),
    );
    let record = evaluate_response(
        noerror,
        msg.authentic_data(),
        msg.truncated(),
        &txts,
        &ticker,
    )?;
    let (address, recipient_name, tx_description) = parse_oa1_record(&record)?;

    // For Monero, re-validate the resolved address against the active network so a
    // poisoned/misformatted record can never reach prepare_transfer.
    if ticker == "xmr" {
        let network = app.state::<WalletState>().get_network().await;
        MoneroAddress::from_str(network, &address)
            .map_err(|e| format!("resolved XMR address failed validation: {e}"))?;
    }

    crate::emit_log(&app, "OPENALIAS", "success", &format!("{fqdn} → {address}"));
    Ok(OpenAliasResult {
        address,
        recipient_name,
        tx_description,
        dnssec: true,
        ticker,
    })
}

#[cfg(test)]
mod openalias_tests {
    use super::*;

    #[test]
    fn mullvad_first_then_an_http1_capable_fallback() {
        assert_eq!(
            OPENALIAS_DOH_ENDPOINTS[0],
            "https://dns.mullvad.net/dns-query"
        );
        assert!(OPENALIAS_DOH_ENDPOINTS.len() >= 2);
        assert!(OPENALIAS_DOH_ENDPOINTS
            .iter()
            .all(|e| e.starts_with("https://")));
    }

    #[test]
    fn normalize_email_form() {
        assert_eq!(
            normalize_openalias_name("Donate@GetMonero.org").unwrap(),
            "donate.getmonero.org"
        );
    }
    #[test]
    fn normalize_strips_trailing_dot() {
        assert_eq!(
            normalize_openalias_name("donate.getmonero.org.").unwrap(),
            "donate.getmonero.org"
        );
    }
    #[test]
    fn normalize_rejects_bare_handle() {
        assert!(normalize_openalias_name("alice").is_err());
        assert!(normalize_openalias_name("@alice").is_err());
    }
    #[test]
    fn normalize_rejects_whitespace() {
        assert!(normalize_openalias_name("foo bar.com").is_err());
    }

    #[test]
    fn parse_valid_xmr_record() {
        let rec = "oa1:xmr recipient_address=44AFFq5kSiGBoZ;recipient_name=Monero Donations;";
        let (addr, name, _) = parse_oa1_record(rec).unwrap();
        assert_eq!(addr, "44AFFq5kSiGBoZ");
        assert_eq!(name.as_deref(), Some("Monero Donations"));
    }
    #[test]
    fn parse_missing_address_errs() {
        assert!(parse_oa1_record("oa1:xmr recipient_name=Foo;").is_err());
    }
    #[test]
    fn select_wrong_ticker_errs() {
        let txts = vec!["oa1:btc recipient_address=bc1qxyz;".to_string()];
        assert!(select_oa1_record(&txts, "xmr").is_err());
    }
    #[test]
    fn select_ambiguous_errs() {
        let txts = vec![
            "oa1:xmr recipient_address=AAA;".to_string(),
            "oa1:xmr recipient_address=BBB;".to_string(),
        ];
        assert!(select_oa1_record(&txts, "xmr").is_err());
    }
    #[test]
    fn select_identical_dupes_ok() {
        let txts = vec![
            "oa1:xmr recipient_address=AAA;".to_string(),
            "oa1:xmr recipient_address=AAA;".to_string(),
        ];
        assert_eq!(
            select_oa1_record(&txts, "xmr").unwrap(),
            "oa1:xmr recipient_address=AAA;"
        );
    }
    #[test]
    fn select_ignores_non_oa1_txt() {
        let txts = vec![
            "v=spf1 include:_spf.google.com ~all".to_string(),
            "oa1:xmr recipient_address=AAA;".to_string(),
        ];
        let rec = select_oa1_record(&txts, "xmr").unwrap();
        assert_eq!(oa1_field(&rec, "recipient_address").as_deref(), Some("AAA"));
    }
    #[test]
    fn oa1_prefix_not_confused_by_similar_ticker() {
        let txts = vec!["oa1:xmrig recipient_address=ZZZ;".to_string()];
        assert!(select_oa1_record(&txts, "xmr").is_err());
    }

    #[test]
    fn evaluate_rejects_ad_false() {
        let txts = vec!["oa1:xmr recipient_address=AAA;".to_string()];
        assert!(evaluate_response(true, false, false, &txts, "xmr").is_err());
    }
    #[test]
    fn evaluate_rejects_non_noerror() {
        let txts = vec!["oa1:xmr recipient_address=AAA;".to_string()];
        assert!(evaluate_response(false, true, false, &txts, "xmr").is_err());
    }
    #[test]
    fn evaluate_rejects_truncated() {
        let txts = vec!["oa1:xmr recipient_address=AAA;".to_string()];
        assert!(evaluate_response(true, true, true, &txts, "xmr").is_err());
    }
    #[test]
    fn evaluate_rejects_empty_answer() {
        assert!(evaluate_response(true, true, false, &[], "xmr").is_err());
    }
    #[test]
    fn evaluate_accepts_valid() {
        let txts = vec!["oa1:xmr recipient_address=AAA;recipient_name=Foo;".to_string()];
        assert_eq!(
            evaluate_response(true, true, false, &txts, "xmr").unwrap(),
            txts[0]
        );
    }
}

/// The shell's own version (Cargo.toml / tauri.conf.json), for bug reports: RipleyOS's Feedback
/// app shows "native Terminal 2.1.0" next to the web build id. Shells predating this command are
/// reported as "version unknown" by the web side, which feature-detects it.
#[tauri::command]
pub fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Parse `gdbus call ... org.freedesktop.portal.Settings.ReadOne` stdout for
/// `org.freedesktop.appearance reduced-motion`.
///
/// `gdbus` formats the GVariant reply as `(<uint32 2>,)` (modern GLib) or
/// `(uint32 2, )` depending on version. Trimming non-digit characters off each
/// whitespace token extracts the numeric preference cleanly across both:
/// `0` = no preference (`false`), `1` = subtle / `2` = reduce (`true`).
fn parse_portal_reduced_motion(stdout: &str) -> Option<bool> {
    stdout.split_whitespace().find_map(|tok| {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | ','));
        cleaned.parse::<u32>().ok().map(|n| n != 0)
    })
}

/// Whether the desktop environment asks for REDUCED MOTION.
///
/// WebKitGTK's `prefers-reduced-motion: reduce` media query does not reliably track the
/// desktop setting on Linux, so the renderer probes the system directly. Two sources, both
/// read with a fixed-argv Command (no shell — the ROS windows deliberately exclude shell:*):
///   1. GSettings `org.gnome.desktop.interface enable-animations` — "false" means animations OFF.
///   2. xdg-desktop-portal `org.freedesktop.appearance reduced-motion` via gdbus —
///      1 (subtle) or 2 (reduce) mean reduced; this is what KDE Plasma 6 publishes.
/// Returns None when neither source answers (non-Linux host, tool missing, or no session
/// bus) — callers fall back to the media-query path.
#[tauri::command]
pub fn get_desktop_reduced_motion() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        // 1. GSettings enable-animations.
        if let Ok(out) = std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "enable-animations"])
            .output()
        {
            if out.status.success() {
                let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
                match value.as_str() {
                    "false" => return Some(true),
                    "true" => return Some(false),
                    _ => {}
                }
            }
        }

        // 2. xdg-desktop-portal Settings (KDE Plasma 6 / portal-aware compositors).
        if let Ok(out) = std::process::Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.portal.Desktop",
                "--object-path",
                "/org/freedesktop/portal/desktop",
                "--method",
                "org.freedesktop.portal.Settings.ReadOne",
                "org.freedesktop.appearance",
                "reduced-motion",
            ])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(reduced) = parse_portal_reduced_motion(&text) {
                    return Some(reduced);
                }
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod portal_reduced_motion_tests {
    use super::parse_portal_reduced_motion;

    #[test]
    fn parses_modern_gvariant_variant_wrapping() {
        assert_eq!(parse_portal_reduced_motion("(<uint32 0>,)\n"), Some(false));
        assert_eq!(parse_portal_reduced_motion("(<uint32 1>,)\n"), Some(true));
        assert_eq!(parse_portal_reduced_motion("(<uint32 2>,)\n"), Some(true));
    }

    #[test]
    fn parses_unwrapped_tuple_format() {
        assert_eq!(parse_portal_reduced_motion("(uint32 0, )"), Some(false));
        assert_eq!(parse_portal_reduced_motion("(uint32 2, )"), Some(true));
    }

    #[test]
    fn returns_none_on_empty_or_error_output() {
        assert_eq!(parse_portal_reduced_motion(""), None);
        assert_eq!(parse_portal_reduced_motion("Error: GDBus.Error"), None);
    }
}

/// Put a PNG on the system clipboard as an IMAGE.
///
/// The webview cannot do this itself: WKWebView exposes a text-only clipboard, so RipleyOS's
/// window-screenshot silently fell back to writing a file in the desktop build while working fine
/// in a browser. `navigator.clipboard.write` with an image is simply unavailable there.
///
/// Takes base64 rather than a byte array because that is what crosses the IPC boundary cheaply and
/// without the argument being reinterpreted as a JSON number array.
#[tauri::command]
pub async fn clipboard_write_image(app: AppHandle, png_base64: String) -> Result<(), String> {
    use base64::Engine as _;
    use tauri_plugin_clipboard_manager::ClipboardExt;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(png_base64.as_bytes())
        .map_err(|e| format!("clipboard image is not valid base64: {e}"))?;
    // Decoded here rather than trusted: a malformed PNG must be a clean error, not a panic that
    // takes the app down for a screenshot.
    let image = tauri::image::Image::from_bytes(&bytes)
        .map_err(|e| format!("clipboard image is not a readable PNG: {e}"))?;
    app.clipboard()
        .write_image(&image)
        .map_err(|e| format!("clipboard rejected the image: {e}"))
}

/// Snapshot a REGION of the webview and return it as base64 PNG.
///
/// Why native: the web path serialises the whole window into one `data:` URI and loads it into an
/// <img>. On a large window at devicePixelRatio 2 that document can exceed what the webview will
/// decode, and it re-RENDERS rather than capturing, so effects like backdrop-filter come out
/// approximated. WKWebView snapshots what it actually drew.
///
/// Why `takeSnapshot` rather than a display-capture crate: it is the webview snapshotting ITSELF,
/// so macOS asks for no Screen Recording permission. Putting a TCC prompt in front of "copy this
/// window" would be a poor trade in a privacy-focused OS.
///
/// The rect is in CSS points (the webview's own coordinate space), which is what
/// getBoundingClientRect gives the caller — no scale-factor conversion here; WKWebView renders the
/// snapshot at the backing scale itself.
#[cfg(target_os = "macos")]
#[tauri::command]
pub async fn capture_window_png(
    app: AppHandle,
    label: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<String, String> {
    use block2::RcBlock;
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
    use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize};
    use objc2_web_kit::{WKSnapshotConfiguration, WKWebView};

    let full_view = !label.is_empty() && width == 0.0 && height == 0.0;
    if !full_view && !(width >= 1.0 && height >= 1.0) {
        return Err("capture rect must have a positive size".into());
    }

    // The main webview is labelled "main" or "ros" depending on ui_mode, so the caller is not asked
    // to know: an empty label prefers the primary ROS/main webview (using `get_webview`, NOT
    // `get_webview_window`, so capturing keeps working after child embeds `ros-embed` / `xapp` attach).
    // An `"embed:<tabId>"` label resolves to that Browser tab's child `WKWebView` (or `ros-embed`),
    // and any other non-empty label resolves directly via `app.get_webview(&label)`.
    let win = if label.is_empty() {
        app.get_webview("ros")
            .or_else(|| app.get_webview("main"))
            .or_else(|| {
                let mut wins: Vec<_> = app.webviews().into_iter().collect();
                wins.sort_by_key(|(l, _)| l.clone());
                wins.into_iter().map(|(_, w)| w).next()
            })
            .ok_or_else(|| "no webview window to capture".to_string())?
    } else if let Some(raw_tk) = label.strip_prefix("embed:") {
        let tk = sanitize_embed_tab_key(Some(raw_tk));
        let target_lbl = EMBED_TABS
            .lock()
            .ok()
            .and_then(|m| m.get(&tk).map(|r| r.label.clone()))
            .unwrap_or_else(|| embed_label_for_tab(&tk));
        app.get_webview(&target_lbl)
            .or_else(|| app.get_webview(EMBED_LABEL))
            .ok_or_else(|| format!("no embedded browser webview '{target_lbl}'"))?
    } else {
        app.get_webview(&label)
            .ok_or_else(|| format!("no webview window '{label}'"))?
    };

    let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();

    win.with_webview(move |pw| {
        // SAFETY: on macOS tauri's webview handle IS a WKWebView; the same cast is used by
        // embed_pin_zoom above.
        let view = unsafe { &*(pw.inner() as *const WKWebView) };

        // with_webview runs its closure on the main thread; ASK for the marker rather than
        // asserting it, so a future change of that guarantee fails loudly instead of being UB.
        let mtm = match objc2::MainThreadMarker::new() {
            Some(m) => m,
            None => {
                let _ = tx.send(Err("snapshot must be taken on the main thread".into()));
                return;
            }
        };
        let cfg = unsafe { WKSnapshotConfiguration::new(mtm) };
        if !full_view {
            unsafe {
                cfg.setRect(NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)));
            }
        }

        let tx2 = tx.clone();
        let handler = RcBlock::new(
            move |image: *mut NSImage, _err: *mut objc2_foundation::NSError| {
                let out = (|| -> Result<Vec<u8>, String> {
                    if image.is_null() {
                        return Err("the webview returned no snapshot".into());
                    }
                    // SAFETY: non-null image owned by the callback for its duration.
                    let image: &NSImage = unsafe { &*image };
                    let tiff = unsafe { image.TIFFRepresentation() }
                        .ok_or_else(|| "snapshot had no bitmap representation".to_string())?;
                    let rep = unsafe { NSBitmapImageRep::imageRepWithData(&tiff) }
                        .ok_or_else(|| "snapshot could not be read as a bitmap".to_string())?;
                    let png = unsafe {
                        rep.representationUsingType_properties(
                            NSBitmapImageFileType::PNG,
                            &NSDictionary::new(),
                        )
                    }
                    .ok_or_else(|| "snapshot could not be encoded as PNG".to_string())?;
                    Ok(png.to_vec())
                })();
                let _ = tx2.send(out);
            },
        );

        unsafe {
            view.takeSnapshotWithConfiguration_completionHandler(Some(&cfg), &handler);
        }
    })
    .map_err(|e| format!("could not reach the webview: {e}"))?;

    // The completion handler runs on the main queue; this command is async and off it, so a bounded
    // wait here cannot deadlock the UI. A timeout rather than a block: a snapshot that never calls
    // back must surface as an error the caller can fall back from, not a hung screenshot.
    let bytes = rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "the webview did not return a snapshot in time".to_string())??;

    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
pub async fn capture_window_png(
    _app: AppHandle,
    _label: String,
    _x: f64,
    _y: f64,
    _width: f64,
    _height: f64,
) -> Result<String, String> {
    // Only macOS has the WKWebView snapshot path; every other target keeps the DOM rasteriser.
    Err("native window capture is macOS-only".into())
}
