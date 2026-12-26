//! Android networking, CORS-free fetch (over Tor / custom SOCKS5 / clearnet),
//! public web reader, and DNSSEC-gated OpenAlias DoH resolution.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};
use hickory_proto::serialize::binary::BinEncodable;
use monero_address::MoneroAddress;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::android_policy::public_ip;
use crate::wallet::WalletState;

const KYC_API_ONION: &str = "kycripxmrmlmkfaqf4hwchilhtrp36nu6vyjoh3e7rmsgmyylxfm25ad.onion";
const FETCH_MAX_RESPONSE: usize = 32 * 1024 * 1024;
const FETCH_MAX_REQUEST: usize = 16 * 1024 * 1024;
const AGENT_WEB_READ_MAX_BYTES: usize = 1024 * 1024;

const OPENALIAS_DOH_ENDPOINTS: &[&str] = &[
    "https://dns.mullvad.net/dns-query",
    "https://doh.dns.sb/dns-query",
];

fn is_onion(url: &str) -> bool {
    match tauri::Url::parse(url) {
        Ok(u) => u
            .host_str()
            .map(|h| h.to_ascii_lowercase().ends_with(".onion"))
            .unwrap_or(false),
        Err(_) => url.to_ascii_lowercase().contains(".onion"),
    }
}

/// Authority-anchored rewrite of `https://api.kyc.rip/...` to its `.onion` hidden service.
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

pub(crate) fn resolve_fetch_route<'a>(mode: &'a str, target_url: &str) -> &'a str {
    if mode == "custom" {
        "custom"
    } else if is_onion(target_url) {
        "tor"
    } else {
        mode
    }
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
        if !public_ip(ip) {
            return Err("Private/loopback IP destinations are blocked".into());
        }
    } else if raw_host.contains(':') || raw_host.contains('[') || raw_host.contains(']') {
        return Err("Malformed IPv6 host literal".into());
    }
    Ok(())
}

/// Read a string field from config.json, if present (same confined-read pattern as
/// `wallet::scanner::read_config_str`, kept local so the fetch guard needs no new pub API).
fn read_config_string(app: &AppHandle, key: &str) -> Option<String> {
    let dir = crate::paths::data_dir(app).ok()?;
    let path = dir.join("config.json");
    crate::paths::read_confined_to_string(&path)
        .ok()
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
        .and_then(|v| v.get(key).and_then(|m| m.as_str()).map(String::from))
}

/// Pure core of the custom-Esplora allowlist: the request's ORIGIN (scheme + host +
/// effective port, paths ignored) must equal the origin of the user's configured custom
/// Esplora backend URL. Anything else — other hosts, other ports, a scheme downgrade —
/// keeps the default deny.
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

/// Custom-Esplora allowlist for the private/loopback deny. The default deny stays: a
/// private/loopback destination is exempt ONLY when the user explicitly opted in via the
/// Bitcoin backend modal ("Allow private/LAN node on this device" → `esploraAllowPrivateNode`)
/// AND the request origin is exactly their persisted custom backend (`esploraBackendUrl`).
/// Both keys are written together by that one user action; the URL-match leg stops the
/// opt-in from becoming a blanket private-network allow for arbitrary fetches.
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

fn allowed_resolved_ip(host: &str, ip: IpAddr) -> bool {
    if public_ip(ip) {
        return true;
    }
    // Android/macOS TUN proxies (Clash/Surge/Mihomo) map public hostnames into RFC 2544
    // Fake-IP space (198.18.0.0/15). Literal IP URLs are still rejected by validate_non_onion_host.
    host.parse::<IpAddr>().is_err() && is_tun_fake_ip(ip)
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

/// Shared raw-bytes GET used by the signed OTA updater (`updater::check_and_stage_update`).
pub async fn proxied_get_bytes(
    app: &AppHandle,
    url: &str,
    timeout: Duration,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>, String> {
    let mode = crate::wallet::scanner::read_routing_mode(app);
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

    let route = resolve_fetch_route(&mode, &target);
    let cap_usize = max_bytes.map(|c| c.min(usize::MAX as u64) as usize);

    match route {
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
            let client = reqwest::Client::builder()
                .redirect(safe_redirect_policy())
                .build()
                .map_err(|e| e.to_string())?;
            let mut resp = client
                .get(&target)
                .header(
                    "User-Agent",
                    concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")),
                )
                .timeout(timeout)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if let (Some(cap), Some(len)) = (max_bytes, resp.content_length()) {
                if len > cap {
                    return Err(format!("response too large: {len} > {cap} bytes"));
                }
            }
            let mut buf = Vec::new();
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
    }
}

#[derive(serde::Deserialize)]
pub struct RosFetchReq {
    pub url: String,
    pub method: Option<String>,
    pub headers: Option<HashMap<String, String>>,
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

async fn route_fetch(
    app: &AppHandle,
    req: &RosFetchReq,
) -> Result<(u16, HashMap<String, String>, Vec<u8>), String> {
    let mode = crate::wallet::scanner::read_routing_mode(app);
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
    // Custom-Esplora allowlist: private/loopback destinations are exempt from the deny
    // ONLY for the user's own opted-in backend node (see custom_esplora_private_allowed).
    let esplora_private = !onion && custom_esplora_private_allowed(app, &parsed);
    if !onion {
        if parsed.scheme() != "https" && parsed.scheme() != "http" {
            return Err("Only http(s) URLs are supported".into());
        }
        if esplora_private {
            // Keep the credentials ban even on the allowlisted origin.
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err("URL credentials are not allowed".into());
            }
        } else {
            validate_non_onion_host(&parsed)?;
        }
    }

    let route = resolve_fetch_route(&mode, &target);
    let header_pairs: Vec<(String, String)> = req
        .headers
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    match route {
        "tor" => match app.state::<crate::tor::TorState>().get_fetch_client().await {
            Some(tor) => {
                let m = hyper::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
                crate::tor::tor_request_full(
                    &tor,
                    m,
                    &target,
                    body,
                    &header_pairs,
                    Some(FETCH_MAX_RESPONSE),
                )
                .await
            }
            None => Err("Tor is enabled but not connected yet".into()),
        },
        "custom" => {
            let raw_proxy = crate::wallet::scanner::read_proxy_address(app);
            let trimmed = raw_proxy.trim();
            if trimmed.is_empty() {
                return Err("Custom routing selected but no proxy address is set".into());
            }
            // Normalize bare `host:port` → `socks5h://host:port` and `socks5://` → `socks5h://`
            // so DNS always resolves remotely through the custom proxy without clearnet leaks.
            let normalized = if let Some(rest) = trimmed.strip_prefix("socks5://") {
                format!("socks5h://{rest}")
            } else if trimmed.contains("://") {
                trimmed.to_string()
            } else {
                format!("socks5h://{trimmed}")
            };
            let px = reqwest::Proxy::all(&normalized).map_err(|e| e.to_string())?;
            ros_reqwest(
                reqwest::Client::builder().proxy(px),
                &method,
                &target,
                &req.headers,
                &body,
                has_body,
            )
            .await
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
                let addrs: Vec<_> = tokio::time::timeout(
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
            ros_reqwest(builder, &method, &target, &req.headers, &body, has_body).await
        }
    }
}

async fn ros_reqwest(
    builder: reqwest::ClientBuilder,
    method: &str,
    url: &str,
    headers: &Option<HashMap<String, String>>,
    body: &[u8],
    has_body: bool,
) -> Result<(u16, HashMap<String, String>, Vec<u8>), String> {
    let client = builder
        .timeout(Duration::from_secs(30))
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
    let mut resp_headers = HashMap::new();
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

#[tauri::command]
pub async fn ros_native_fetch(app: AppHandle, req: RosFetchReq) -> Result<Value, String> {
    match route_fetch(&app, &req).await {
        Ok((status, headers, bytes)) => Ok(json!({
            "ok": status < 400,
            "status": status,
            "headers": headers,
            "body": String::from_utf8_lossy(&bytes),
        })),
        Err(e) => Ok(json!({
            "ok": false,
            "status": 502,
            "headers": HashMap::<String, String>::new(),
            "body": e,
        })),
    }
}

#[tauri::command]
pub async fn ros_native_fetch_bytes(
    app: AppHandle,
    req: RosFetchReq,
) -> Result<tauri::ipc::Response, String> {
    let (status, _headers, bytes) = route_fetch(&app, &req).await?;
    if status >= 400 {
        return Err(format!("upstream {status}"));
    }
    Ok(tauri::ipc::Response::new(bytes))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentWebReadResponse {
    status: u16,
    final_url: String,
    content_type: Option<String>,
    body: String,
}

#[tauri::command]
pub async fn agent_web_read(app: AppHandle, url: String) -> Result<AgentWebReadResponse, String> {
    let parsed = tauri::Url::parse(&url).map_err(|_| "web_read requires a valid absolute URL")?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("web_read allows only http:// or https:// URLs".into());
    }
    if !is_onion(&url) {
        validate_non_onion_host(&parsed)?;
    }
    let req = RosFetchReq {
        url: url.clone(),
        method: Some("GET".into()),
        headers: None,
        body: None,
        body_base64: None,
    };
    let (status, headers, mut bytes) = route_fetch(&app, &req).await?;
    if bytes.len() > AGENT_WEB_READ_MAX_BYTES {
        bytes.truncate(AGENT_WEB_READ_MAX_BYTES);
    }
    Ok(AgentWebReadResponse {
        status,
        final_url: url,
        content_type: headers
            .get("content-type")
            .cloned()
            .or_else(|| Some("text/plain".into())),
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenAliasResult {
    pub address: String,
    pub recipient_name: Option<String>,
    pub tx_description: Option<String>,
    pub dnssec: bool,
    pub ticker: String,
}

fn normalize_openalias_name(raw: &str) -> Result<String, String> {
    let s = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let fqdn = if let Some((local, domain)) = s.split_once('@') {
        if local.is_empty() || domain.is_empty() || domain.contains('@') {
            return Err("Invalid OpenAlias name".into());
        }
        format!("{local}.{domain}")
    } else {
        s
    };
    if fqdn.is_empty() || !fqdn.contains('.') || fqdn.len() > 253 {
        return Err("Invalid OpenAlias domain".into());
    }
    Ok(fqdn)
}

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

fn oa1_field(record: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let pos = record.find(&needle)?;
    let rest = &record[pos + needle.len()..];
    let val = rest.split(';').next()?.trim();
    Some(val.trim_matches('"').to_string())
}

#[tauri::command]
pub async fn resolve_openalias(
    app: AppHandle,
    name: String,
    ticker: String,
) -> Result<OpenAliasResult, String> {
    let ticker = ticker.trim().to_ascii_lowercase();
    if ticker.is_empty() {
        return Err("ticker is required".into());
    }
    let fqdn = normalize_openalias_name(&name)?;
    let query = build_doh_query(&fqdn)?;
    let mode = crate::wallet::scanner::read_routing_mode(&app);
    let headers: &[(&str, &str)] = &[("Accept", "application/dns-message")];

    let mut last_err = String::new();
    let mut answer: Option<Message> = None;
    for endpoint in OPENALIAS_DOH_ENDPOINTS {
        let url = format!("{endpoint}?dns={query}");
        let res: Result<Vec<u8>, String> = match mode.as_str() {
            "tor" => match app.state::<crate::tor::TorState>().get_fetch_client().await {
                Some(tor) => crate::tor::tor_get_with_headers(&tor, &url, headers).await,
                None => {
                    return Err(
                        "Tor is not connected yet (required for OpenAlias resolution)".into(),
                    )
                }
            },
            "custom" => {
                let proxy = crate::wallet::scanner::read_proxy_address(&app);
                if proxy.trim().is_empty() {
                    return Err("Custom routing selected but no proxy address is set".into());
                }
                crate::tor::socks_get_with_headers(&proxy, &url, headers).await
            }
            _ => {
                let resp = reqwest::Client::new()
                    .get(&url)
                    .header("Accept", "application/dns-message")
                    .header(
                        "User-Agent",
                        concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")),
                    )
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .map_err(|e| e.to_string());
                match resp {
                    Ok(r) if r.status().is_success() => {
                        r.bytes().await.map(|b| b.to_vec()).map_err(|e| e.to_string())
                    }
                    Ok(r) => Err(format!("HTTP {}", r.status())),
                    Err(e) => Err(e),
                }
            }
        };
        match res {
            Ok(bytes) => match Message::from_vec(&bytes) {
                Ok(msg) => {
                    answer = Some(msg);
                    break;
                }
                Err(e) => last_err = format!("{endpoint}: unreadable DNS ({e})"),
            },
            Err(e) => last_err = format!("{endpoint}: {e}"),
        }
    }

    let msg = answer.ok_or_else(|| format!("no DoH resolver answered ({last_err})"))?;
    if msg.truncated() {
        return Err("DNS response was truncated (TC=1)".into());
    }
    if msg.response_code() != ResponseCode::NoError {
        return Err("DNS lookup failed".into());
    }
    if !msg.authentic_data() {
        return Err("DNSSEC not validated (AD=0)".into());
    }

    let prefix = format!("oa1:{ticker}");
    let txts = extract_txt_records(&msg);
    let matches: Vec<&String> = txts
        .iter()
        .filter(|t| {
            let l = t.trim().to_ascii_lowercase();
            l.starts_with(&format!("{prefix} ")) || l.starts_with(&format!("{prefix};"))
        })
        .collect();
    if matches.is_empty() {
        return Err(format!("No OpenAlias record found for {ticker}"));
    }
    if matches.len() > 1 {
        return Err(format!("Multiple OpenAlias records found for {ticker}"));
    }
    let record = matches[0];
    let address = oa1_field(record, "recipient_address")
        .filter(|s| !s.is_empty())
        .ok_or("OpenAlias record missing recipient_address")?;
    let recipient_name = oa1_field(record, "recipient_name").filter(|s| !s.is_empty());
    let tx_description = oa1_field(record, "tx_description").filter(|s| !s.is_empty());

    if ticker == "xmr" {
        let network = app.state::<WalletState>().get_network().await;
        MoneroAddress::from_str(network, &address)
            .map_err(|e| format!("resolved XMR address failed validation: {e}"))?;
    }

    Ok(OpenAliasResult {
        address,
        recipient_name,
        tx_description,
        dnssec: true,
        ticker,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> tauri::Url {
        tauri::Url::parse(s).unwrap()
    }

    /// The reported defect (finding 5261): a user-configured LAN node
    /// http://192.168.0.245:8899/api must be origin-matched exactly — the same
    /// origin on any path is allowed, everything one field off stays denied.
    #[test]
    fn esplora_origin_match_is_exact_on_scheme_host_and_port() {
        assert!(target_matches_configured_origin(
            &url("http://192.168.0.245:8899/api"),
            "http://192.168.0.245:8899/api"
        ));
        // Path is irrelevant — only the ORIGIN is allowlisted.
        assert!(target_matches_configured_origin(
            &url("http://192.168.0.245:8899/api/blocks/tip/height"),
            "http://192.168.0.245:8899/api"
        ));
        // Deny: different host in the same LAN, different port, scheme mismatch.
        assert!(!target_matches_configured_origin(
            &url("http://192.168.0.246:8899/api"),
            "http://192.168.0.245:8899/api"
        ));
        assert!(!target_matches_configured_origin(
            &url("http://192.168.0.245:3002/api"),
            "http://192.168.0.245:8899/api"
        ));
        assert!(!target_matches_configured_origin(
            &url("https://192.168.0.245:8899/api"),
            "http://192.168.0.245:8899/api"
        ));
        // Deny: absent or garbage configured URL (no opt-in URL → no exemption).
        assert!(!target_matches_configured_origin(
            &url("http://192.168.0.245:8899/api"),
            ""
        ));
        assert!(!target_matches_configured_origin(
            &url("http://192.168.0.245:8899/api"),
            "not a url"
        ));
        // Explicit default port == omitted port; hostname case-insensitive.
        assert!(target_matches_configured_origin(
            &url("http://10.0.0.5:80/api"),
            "http://10.0.0.5/api"
        ));
        assert!(target_matches_configured_origin(
            &url("http://umbrel.local:3006/api"),
            "http://UMBREL.local:3006/api"
        ));
    }

    /// The default deny itself is unchanged: private/loopback literal IPs and
    /// local names are still rejected by validate_non_onion_host; the exemption
    /// lives only in the custom-Esplora caller in route_fetch.
    #[test]
    fn default_deny_still_blocks_private_and_local() {
        assert!(validate_non_onion_host(&url("http://192.168.0.245:8899/api")).is_err());
        assert!(validate_non_onion_host(&url("http://127.0.0.1/api")).is_err());
        assert!(validate_non_onion_host(&url("http://[::1]/api")).is_err());
        assert!(validate_non_onion_host(&url("http://localhost./api")).is_err());
        assert!(validate_non_onion_host(&url("http://umbrel.local:3006/api")).is_err());
        assert!(validate_non_onion_host(&url("https://mempool.space/api")).is_ok());
    }

    #[test]
    fn custom_mode_routes_onion_via_custom_proxy_and_anchors_kyc_rewrite() {
        assert_eq!(
            resolve_fetch_route("custom", &format!("http://{KYC_API_ONION}/api/v1/stats")),
            "custom"
        );
        assert_eq!(
            resolve_fetch_route("clearnet", &format!("http://{KYC_API_ONION}/api/v1/stats")),
            "tor"
        );
        assert_eq!(
            rewrite_kyc_api_to_onion("https://api.kyc.rip.attacker.tld/v1"),
            "https://api.kyc.rip.attacker.tld/v1"
        );
        assert_eq!(
            rewrite_kyc_api_to_onion("https://api.kyc.rip/v1?x=https://api.kyc.rip/y"),
            format!("http://{KYC_API_ONION}/api/v1?x=https://api.kyc.rip/y")
        );
    }
}
