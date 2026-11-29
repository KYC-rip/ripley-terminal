//! Isolated `arti` Tor TCP bridge for the RipleyOS Linux Subsystem (Phase A2).
//!
//! Architecture & security invariants (plans/linux-sandbox-and-vault.md):
//!   - Every Linux VM session gets its own `TorClient::isolated_client()` so guest traffic
//!     never shares Tor circuits with RipleyOS wallet RPC, Nostr relays, or the ROS Browser.
//!   - Strict destination filter (`validate_linux_net_target`): blocks loopback, RFC1918,
//!     link-local, CGNAT, Fake-IP, multicast, `.local`/`.internal`/`.lan`, single-label hosts,
//!     and port 0. Never falls back to direct clearnet `TcpStream`.
//!   - Allows public clearnet hostnames/IPs (resolved at Tor exit — zero local DNS leak)
//!     and valid v3 `.onion` services (56 base32 chars + `.onion`).
//!   - Hard resource caps: max 4 sessions, max 32 concurrent TCP streams per session,
//!     64 KiB max write chunk, 30 s connect timeout, full task/stream teardown on session close.
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use arti_client::TorClient;
use base64::Engine as _;
use rand::RngCore;
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::State;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Mutex};
use tor_rtcompat::PreferredRuntime;

use crate::tor::TorState;

const MAX_SESSIONS: usize = 4;
const MAX_STREAMS_PER_SESSION: usize = 32;
const MAX_WRITE_BYTES: usize = 64 * 1024;
const STREAM_QUEUE_DEPTH: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_BUF_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LinuxNetEvent {
    Connected {
        #[serde(rename = "streamId")]
        stream_id: u32,
    },
    Data {
        #[serde(rename = "streamId")]
        stream_id: u32,
        #[serde(rename = "dataB64")]
        data_b64: String,
    },
    End {
        #[serde(rename = "streamId")]
        stream_id: u32,
    },
    Close {
        #[serde(rename = "streamId")]
        stream_id: u32,
        error: Option<String>,
    },
}

enum StreamCmd {
    Write(Vec<u8>),
    HalfClose,
    Destroy,
}

struct StreamHandle {
    tx: mpsc::Sender<StreamCmd>,
    task: tokio::task::JoinHandle<()>,
}

struct LinuxNetSession {
    tor: TorClient<PreferredRuntime>,
    channel: Channel<LinuxNetEvent>,
    streams: Mutex<HashMap<u32, StreamHandle>>,
}

impl LinuxNetSession {
    async fn close_all(&self) {
        let mut map = self.streams.lock().await;
        for (_, h) in map.drain() {
            let _ = h.tx.try_send(StreamCmd::Destroy);
            h.task.abort();
        }
    }
}

pub struct LinuxNetState {
    sessions: Arc<Mutex<HashMap<String, Arc<LinuxNetSession>>>>,
}

impl LinuxNetState {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<LinuxNetSession>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, s)| s).collect()
        };
        for s in sessions {
            s.close_all().await;
        }
    }
}

/// Public routable IP check (mirrors `android_policy::public_ip`).
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let b = a.octets();
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_multicast()
                || a.is_broadcast()
                || a.is_documentation()
                || b[0] == 0
                || b[0] >= 224
                || (b[0] == 100 && (64..=127).contains(&b[1]))
                || (b[0] == 198 && (18..=19).contains(&b[1]))
                || (b[0] == 192 && b[1] == 0 && b[2] == 0)
                || (b[0] == 192 && b[1] == 88 && b[2] == 99))
        }
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let b = a.segments();
            // Global unicast (2000::/3), excluding documentation (2001:db8::/32).
            (b[0] & 0xe000) == 0x2000 && !(b[0] == 0x2001 && b[1] == 0x0db8)
        }
    }
}

fn is_valid_v3_onion(host: &str) -> bool {
    let Some(prefix) = host.strip_suffix(".onion") else {
        return false;
    };
    let label = prefix.rsplit('.').next().unwrap_or("");
    if label.len() != 56 {
        return false;
    }
    label
        .bytes()
        .all(|c| matches!(c, b'a'..=b'z' | b'2'..=b'7'))
}

/// Validate a TCP destination requested by the Linux guest before handing it to `arti`.
/// Returns the normalized hostname/IP on success, or an explicit denial reason.
pub fn validate_linux_net_target(raw_host: &str, port: u16) -> Result<String, String> {
    if port == 0 {
        return Err("Port 0 is not allowed".into());
    }
    let trimmed = raw_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 255 {
        return Err("Invalid destination host".into());
    }
    if trimmed
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || b == b'/' || b == b'@' || b == b'\\')
    {
        return Err("Illegal characters in destination host".into());
    }

    // Block loopback and local/private hostnames unconditionally.
    if trimmed == "localhost"
        || trimmed.ends_with(".localhost")
        || trimmed.ends_with(".local")
        || trimmed.ends_with(".internal")
        || trimmed.ends_with(".lan")
        || trimmed.ends_with(".home.arpa")
        || trimmed == "host.docker.internal"
        || trimmed == "gateway.docker.internal"
    {
        return Err("Loopback and private-network hosts are blocked".into());
    }

    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err("Private/loopback IP destinations are blocked".into());
        }
        return Ok(trimmed);
    }

    if trimmed.ends_with(".onion") {
        if !is_valid_v3_onion(&trimmed) {
            return Err("Only valid v3 .onion addresses are supported".into());
        }
        return Ok(trimmed);
    }

    // Require multi-label DNS hostnames (blocks single-label LAN names like `router`).
    if !trimmed.contains('.') || trimmed.starts_with('.') || trimmed.contains("..") {
        return Err("Single-label or malformed hostnames are blocked".into());
    }
    for label in trimmed.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        {
            return Err("Malformed DNS hostname".into());
        }
    }

    Ok(trimmed)
}

fn new_session_id() -> String {
    let mut buf = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

#[tauri::command]
pub async fn linux_net_session_open(
    tor_state: State<'_, TorState>,
    net_state: State<'_, LinuxNetState>,
    on_event: Channel<LinuxNetEvent>,
) -> Result<String, String> {
    let base_client = tor_state
        .get_client()
        .await
        .ok_or_else(|| "Tor is not connected — connect Tor in Settings → Network first.".to_string())?;

    // Per-VM Tor circuit isolation (strictly separate from wallet RPC, Nostr, and Browser).
    let isolated = base_client.isolated_client();
    let session_id = new_session_id();
    let session = Arc::new(LinuxNetSession {
        tor: isolated,
        channel: on_event,
        streams: Mutex::new(HashMap::new()),
    });

    let mut sessions = net_state.sessions.lock().await;
    if sessions.len() >= MAX_SESSIONS {
        return Err(format!("Too many active Linux Tor sessions (max {MAX_SESSIONS})"));
    }
    sessions.insert(session_id.clone(), session);
    log::info!("[linux-net] opened isolated Tor session {}", &session_id[..8]);
    Ok(session_id)
}

#[tauri::command]
pub async fn linux_net_session_close(
    net_state: State<'_, LinuxNetState>,
    session_id: String,
) -> Result<(), String> {
    let removed = {
        let mut sessions = net_state.sessions.lock().await;
        sessions.remove(&session_id)
    };
    if let Some(session) = removed {
        session.close_all().await;
        log::info!("[linux-net] closed Tor session {}", &session_id[..session_id.len().min(8)]);
    }
    Ok(())
}

#[tauri::command]
pub async fn linux_net_connect(
    net_state: State<'_, LinuxNetState>,
    session_id: String,
    stream_id: u32,
    host: String,
    port: u16,
) -> Result<(), String> {
    let target = validate_linux_net_target(&host, port)?;
    let session = {
        let sessions = net_state.sessions.lock().await;
        sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| "Linux Tor session not found".to_string())?
    };

    {
        let streams = session.streams.lock().await;
        if streams.len() >= MAX_STREAMS_PER_SESSION {
            return Err(format!("Stream limit reached (max {MAX_STREAMS_PER_SESSION})"));
        }
        if streams.contains_key(&stream_id) {
            return Err("Duplicate stream id".into());
        }
    }

    let (tx, mut rx) = mpsc::channel::<StreamCmd>(STREAM_QUEUE_DEPTH);
    let session_ref = session.clone();
    let task = tokio::spawn(async move {
        let connect_res = tokio::time::timeout(
            CONNECT_TIMEOUT,
            session_ref.tor.connect((target.as_str(), port)),
        )
        .await;

        let stream = match connect_res {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let _ = session_ref.channel.send(LinuxNetEvent::Close {
                    stream_id,
                    error: Some(format!("Tor connect failed: {e}")),
                });
                session_ref.streams.lock().await.remove(&stream_id);
                return;
            }
            Err(_) => {
                let _ = session_ref.channel.send(LinuxNetEvent::Close {
                    stream_id,
                    error: Some("Tor connect timed out".into()),
                });
                session_ref.streams.lock().await.remove(&stream_id);
                return;
            }
        };

        if session_ref
            .channel
            .send(LinuxNetEvent::Connected { stream_id })
            .is_err()
        {
            session_ref.streams.lock().await.remove(&stream_id);
            return;
        }

        let (mut rd, mut wr) = stream.split();
        let mut buf = vec![0u8; READ_BUF_BYTES];
        let mut close_err: Option<String> = None;
        let mut read_eof = false;
        let mut write_closed = false;

        loop {
            tokio::select! {
                res = rd.read(&mut buf), if !read_eof => {
                    match res {
                        Ok(0) => {
                            read_eof = true;
                            let _ = session_ref.channel.send(LinuxNetEvent::End { stream_id });
                            if write_closed {
                                break;
                            }
                        }
                        Ok(n) => {
                            let data_b64 = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                            if session_ref.channel.send(LinuxNetEvent::Data { stream_id, data_b64 }).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            close_err = Some(e.to_string());
                            break;
                        }
                    }
                }
                cmd = rx.recv(), if !write_closed => {
                    match cmd {
                        Some(StreamCmd::Write(bytes)) => {
                            if let Err(e) = wr.write_all(&bytes).await {
                                close_err = Some(e.to_string());
                                break;
                            }
                            let _ = wr.flush().await;
                        }
                        Some(StreamCmd::HalfClose) | None => {
                            write_closed = true;
                            let _ = wr.shutdown().await;
                            if read_eof {
                                break;
                            }
                        }
                        Some(StreamCmd::Destroy) => {
                            let _ = wr.shutdown().await;
                            break;
                        }
                    }
                }
            }
        }

        session_ref.streams.lock().await.remove(&stream_id);
        let _ = session_ref.channel.send(LinuxNetEvent::Close {
            stream_id,
            error: close_err,
        });
    });

    session
        .streams
        .lock()
        .await
        .insert(stream_id, StreamHandle { tx, task });
    Ok(())
}

#[tauri::command]
pub async fn linux_net_write(
    net_state: State<'_, LinuxNetState>,
    session_id: String,
    stream_id: u32,
    data_b64: String,
) -> Result<(), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_b64.as_bytes())
        .map_err(|_| "Invalid base64 payload".to_string())?;
    if bytes.is_empty() {
        return Ok(());
    }
    if bytes.len() > MAX_WRITE_BYTES {
        return Err(format!("Write chunk exceeds {MAX_WRITE_BYTES} bytes"));
    }

    let tx = {
        let sessions = net_state.sessions.lock().await;
        let session = sessions
            .get(&session_id)
            .ok_or_else(|| "Linux Tor session not found".to_string())?;
        let streams = session.streams.lock().await;
        streams
            .get(&stream_id)
            .map(|h| h.tx.clone())
            .ok_or_else(|| "Stream not found".to_string())?
    };

    tx.send(StreamCmd::Write(bytes))
        .await
        .map_err(|_| "Stream closed".to_string())
}

#[tauri::command]
pub async fn linux_net_close(
    net_state: State<'_, LinuxNetState>,
    session_id: String,
    stream_id: u32,
    half_close: Option<bool>,
) -> Result<(), String> {
    let session = {
        let sessions = net_state.sessions.lock().await;
        sessions.get(&session_id).cloned()
    };
    let Some(session) = session else {
        return Ok(());
    };
    let cmd = if half_close.unwrap_or(false) {
        StreamCmd::HalfClose
    } else {
        StreamCmd::Destroy
    };
    if let Some(h) = session.streams.lock().await.get(&stream_id) {
        let _ = h.tx.try_send(cmd);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_loopback_private_and_local_destinations() {
        for (host, port) in [
            ("127.0.0.1", 80),
            ("127.0.0.53", 443),
            ("localhost", 8080),
            ("api.localhost", 443),
            ("10.0.0.1", 80),
            ("10.0.2.2", 80),
            ("172.16.0.5", 443),
            ("192.168.1.1", 443),
            ("169.254.169.254", 80),
            ("100.64.0.1", 443),
            ("198.18.0.1", 443),
            ("0.0.0.0", 80),
            ("224.0.0.1", 80),
            ("::1", 443),
            ("[::1]", 443),
            ("fe80::1", 443),
            ("fc00::1", 443),
            ("::ffff:127.0.0.1", 80),
            ("printer.local", 80),
            ("service.internal", 443),
            ("nas.lan", 443),
            ("host.docker.internal", 8080),
            ("router", 80),
            ("example.com", 0),
            ("v2shortaddress12.onion", 80),
            ("", 443),
            ("user@example.com", 443),
        ] {
            assert!(
                validate_linux_net_target(host, port).is_err(),
                "expected {host}:{port} to be blocked"
            );
        }
    }

    #[test]
    fn allows_public_hosts_public_ips_and_v3_onions() {
        assert_eq!(
            validate_linux_net_target("DL-CDN.AlpineLinux.org.", 443).unwrap(),
            "dl-cdn.alpinelinux.org"
        );
        assert_eq!(
            validate_linux_net_target("1.1.1.1", 443).unwrap(),
            "1.1.1.1"
        );
        assert_eq!(
            validate_linux_net_target("[2606:4700:4700::1111]", 443).unwrap(),
            "2606:4700:4700::1111"
        );
        let onion = "rosriprqvi346zjxaxdxfhntf7l2gdba45ou2skk24waewizo3fttdqd.onion";
        assert_eq!(validate_linux_net_target(onion, 80).unwrap(), onion);
        assert_eq!(
            validate_linux_net_target(&format!("sub.{onion}"), 80).unwrap(),
            format!("sub.{onion}")
        );
    }
}
