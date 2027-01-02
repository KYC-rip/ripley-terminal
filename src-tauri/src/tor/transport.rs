//! HTTP-over-Tor transport for the Monero daemon RPC.
//!
//! monero-oxide talks to a daemon through the `HttpTransport` trait. The stock
//! `SimpleRequestTransport` opens clearnet TCP connections with no proxy hook,
//! so it leaks the user's IP to every node. `ArtiTransport` implements the same
//! trait but tunnels each request through an arti `DataStream` (pure-Rust Tor),
//! driving HTTP/1.1 with `hyper` over that stream.
//!
//! Why hyper rather than a hand-rolled parser: monero-oxide reads responses via
//! hyper today (through `simple-request`), so `monerod` is free to reply with
//! chunked transfer-encoding (notably the large `.bin` endpoints). hyper decodes
//! both Content-Length and chunked transparently, so reusing it here is correct
//! by construction. `http_body_util::Limited` enforces the response size limit
//! the trait passes in.
//!
//! Connections are NOT reused: we open a fresh stream per request and drop it
//! once the body is fully read. This sidesteps the trait's "read the full
//! response before reusing the connection" hazard entirely. arti manages circuit
//! reuse internally, so the per-request cost is a stream open, not a circuit build.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use arti_client::TorClient;
use tor_rtcompat::PreferredRuntime;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use tokio_socks::tcp::Socks5Stream;

/// Hard ceiling on a single Tor request — circuits can be slow, but we must not
/// hang a background fetch forever. Applies to connect + TLS + HTTP round-trip.
/// 60s (not 30s) because decoy selection downloads the full ~20MB RingCT output
/// distribution, which over Tor's limited bandwidth can take well past 30s.
const TOR_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

use monero_daemon_rpc::prelude::InterfaceError;
use monero_daemon_rpc::{HttpTransport, MoneroDaemon};

/// An `HttpTransport` that tunnels every request through Tor via arti.
#[derive(Clone)]
pub struct ArtiTransport {
    /// Shared, Arc-backed Tor client. Cloning is cheap; all transports in the
    /// scanner's multi-node pool share one `TorClient` and arti reuses circuits.
    tor: TorClient<PreferredRuntime>,
    host: String,
    port: u16,
}

impl ArtiTransport {
    /// Build a daemon backed by Tor for the given node URL.
    ///
    /// `url` may be `http://host:port`, `host:port`, or a bare `host` (port
    /// defaults to 18081, monerod's standard RPC port). `.onion` hosts are
    /// dialed natively by arti — no exit node is used.
    pub async fn connect(
        tor: TorClient<PreferredRuntime>,
        url: String,
    ) -> Result<MoneroDaemon<ArtiTransport>, InterfaceError> {
        let (host, port) = parse_host_port(&url)?;
        let transport = ArtiTransport { tor, host, port };
        // MoneroDaemon::new validates the connection (calls get_info).
        MoneroDaemon::new(transport).await
    }
}

impl HttpTransport for ArtiTransport {
    fn post(
        &self,
        route: &str,
        body: Vec<u8>,
        response_size_limit: Option<usize>,
    ) -> impl Send + Future<Output = Result<Vec<u8>, InterfaceError>> {
        let tor = self.tor.clone();
        let host = self.host.clone();
        let port = self.port;
        // monero-oxide passes the route without a leading slash (e.g. "json_rpc",
        // "get_info", "get_blocks.bin"); normalize to an origin-form request target.
        let path = if route.starts_with('/') {
            route.to_string()
        } else {
            format!("/{route}")
        };
        async move {
            // Fresh-circuit retry. A large response (get_output_distribution.bin,
            // ~20MB) frequently drops mid-stream over a single Tor circuit
            // ("error reading a body from connection"). Each tor_http call opens a
            // NEW arti stream, so retrying gives the transfer another circuit — which
            // is what lets the currently-syncing node actually complete the download
            // instead of the failover abandoning it after one try.
            const TOR_POST_ATTEMPTS: u32 = 3;
            let mut last_err = String::new();
            for attempt in 1..=TOR_POST_ATTEMPTS {
                match tor_http(
                    &tor,
                    Method::POST,
                    &host,
                    port,
                    &path,
                    body.clone(),
                    response_size_limit,
                )
                .await
                {
                    Ok(bytes) => {
                        crate::wallet::data_budget::record(bytes.len());
                        return Ok(bytes);
                    }
                    Err(e) => {
                        last_err = e;
                        if attempt < TOR_POST_ATTEMPTS {
                            log::warn!("Tor POST {path} to {host}:{port} attempt {attempt}/{TOR_POST_ATTEMPTS} failed ({last_err}); retrying on a fresh circuit");
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                    }
                }
            }
            Err(InterfaceError::InterfaceError(format!(
                "{last_err} (after {TOR_POST_ATTEMPTS} Tor attempts)"
            )))
        }
    }
}

/// An `HttpTransport` that tunnels daemon RPC through an EXTERNAL SOCKS5 proxy
/// (custom/Whonix mode). Unlike `ArtiTransport`, Tor runs outside the app; we
/// just dial node host:port through the user's proxy. `.onion` targets are
/// resolved REMOTELY by the proxy (SOCKS5h), so no exit/local DNS is involved.
///
/// Connections are NOT reused across RPCs (matching `ArtiTransport`): `monerod`'s
/// epee HTTP server silently drops/hangs reused keep-alive sockets after large
/// `get_blocks.bin` responses, which caused a 60 s `TOR_REQUEST_TIMEOUT` stall
/// before Attempt 2 succeeded in ~1.2 s on a fresh stream (ticket #8175618389).
/// Tor/Whonix already reuses the underlying `.onion` circuit across streams.
#[derive(Clone)]
pub struct SocksTransport {
    proxy: String,
    host: String,
    port: u16,
}

impl SocksTransport {
    /// Build a daemon backed by an external SOCKS5 proxy. `proxy` is "host:port"
    /// (e.g. Whonix's 10.152.152.10:9050 or a local 127.0.0.1:9050).
    pub async fn connect(
        proxy: String,
        url: String,
    ) -> Result<MoneroDaemon<SocksTransport>, InterfaceError> {
        if proxy.trim().is_empty() {
            return Err(InterfaceError::InterfaceError(
                "custom routing selected but no proxy address is set".to_owned(),
            ));
        }
        let (host, port) = parse_host_port(&url)?;
        MoneroDaemon::new(SocksTransport { proxy, host, port }).await
    }
}

impl HttpTransport for SocksTransport {
    fn post(
        &self,
        route: &str,
        body: Vec<u8>,
        response_size_limit: Option<usize>,
    ) -> impl Send + Future<Output = Result<Vec<u8>, InterfaceError>> {
        let proxy = self.proxy.clone();
        let host = self.host.clone();
        let port = self.port;
        let path = if route.starts_with('/') {
            route.to_string()
        } else {
            format!("/{route}")
        };
        async move {
            const SOCKS_POST_ATTEMPTS: u32 = 3;
            let is_bin = path.ends_with(".bin");
            let mut attempt_errors: Vec<String> = Vec::with_capacity(SOCKS_POST_ATTEMPTS as usize);
            for attempt in 1..=SOCKS_POST_ATTEMPTS {
                match socks_http(
                    &proxy,
                    Method::POST,
                    &host,
                    port,
                    &path,
                    body.clone(),
                    response_size_limit,
                    attempt,
                    SOCKS_POST_ATTEMPTS,
                )
                .await
                {
                    Ok(bytes) => {
                        crate::wallet::data_budget::record(bytes.len());
                        return Ok(bytes);
                    }
                    Err(e) => {
                        if attempt < SOCKS_POST_ATTEMPTS {
                            log::warn!(
                                "SOCKS POST {path} to {host}:{port} attempt {attempt}/{SOCKS_POST_ATTEMPTS} failed ({e}); retrying on a fresh stream"
                            );
                            let delay_ms = if is_bin {
                                1000 * u64::from(attempt)
                            } else {
                                300 * u64::from(attempt)
                            };
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        attempt_errors.push(format!("{attempt}/{SOCKS_POST_ATTEMPTS}: {e}"));
                    }
                }
            }
            Err(InterfaceError::InterfaceError(format!(
                "SOCKS POST {path} failed after {SOCKS_POST_ATTEMPTS} attempts [{}]",
                attempt_errors.join(" | ")
            )))
        }
    }
}

/// Format an error together with its full `source()` chain so Hyper's generic
/// `"error reading a body from connection"` exposes the underlying IO/HTTP cause
/// (e.g. `unexpected EOF`, `Connection reset by peer`, `incomplete message`).
fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut out = err.to_string();
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !s.is_empty() && !out.contains(&s) {
            out.push_str(": ");
            out.push_str(&s);
        }
        cur = src.source();
    }
    out
}

#[derive(Clone, Debug)]
struct SocksCallRecord {
    path: String,
    bytes: usize,
    conn_ms: u128,
    ttfb_ms: u128,
    body_ms: u128,
    total_ms: u128,
    attempt: u32,
    max_attempts: u32,
}

static SOCKS_BATCH_CALLS: OnceLock<std::sync::Mutex<Vec<SocksCallRecord>>> = OnceLock::new();

fn record_socks_call(rec: SocksCallRecord) {
    let lock = SOCKS_BATCH_CALLS.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    if let Ok(mut g) = lock.lock() {
        // Cap unbounded growth if called outside a batch reset (e.g. background tip poll).
        if g.len() >= 128 {
            g.clear();
        }
        g.push(rec);
    }
}

/// Reset per-batch SOCKS RPC timing accumulator before starting a sync batch.
pub fn reset_socks_batch_stats() {
    if let Some(lock) = SOCKS_BATCH_CALLS.get() {
        if let Ok(mut g) = lock.lock() {
            g.clear();
        }
    }
}

/// Summarize all SOCKS RPCs completed during the most recent batch (single `.bin`
/// call prints conn/ttfb/body verbatim; multi-RPC batches like `height-bulk` print
/// total calls, total KB, and per-endpoint count/KB/duration breakdown).
pub fn take_socks_batch_summary() -> Option<String> {
    let calls: Vec<SocksCallRecord> = SOCKS_BATCH_CALLS
        .get()
        .and_then(|m| m.lock().ok())
        .map(|mut g| std::mem::take(&mut *g))?;
    format_socks_batch_summary(&calls)
}

fn format_socks_batch_summary(calls: &[SocksCallRecord]) -> Option<String> {
    if calls.is_empty() {
        return None;
    }
    if calls.len() == 1 {
        let c = &calls[0];
        let retry_tag = if c.attempt > 1 {
            format!(", try={}/{}", c.attempt, c.max_attempts)
        } else {
            String::new()
        };
        return Some(format!(
            "{} {:.1} KB (conn={}ms, ttfb={}ms, body={}ms{})",
            c.path,
            c.bytes as f64 / 1024.0,
            c.conn_ms,
            c.ttfb_ms,
            c.body_ms,
            retry_tag,
        ));
    }
    let total_bytes: usize = calls.iter().map(|c| c.bytes).sum();
    // Preserve first-seen route order for readable logs.
    let mut by_route: Vec<(String, usize, usize, u128)> = Vec::new();
    for c in calls {
        if let Some(entry) = by_route.iter_mut().find(|(p, _, _, _)| p == &c.path) {
            entry.1 += 1;
            entry.2 += c.bytes;
            entry.3 += c.total_ms;
        } else {
            by_route.push((c.path.clone(), 1, c.bytes, c.total_ms));
        }
    }
    let parts: Vec<String> = by_route
        .into_iter()
        .map(|(p, n, b, ms)| format!("{p}×{n} {:.1} KB {:.1}s", b as f64 / 1024.0, ms as f64 / 1000.0))
        .collect();
    Some(format!(
        "{} RPCs · {:.1} KB ({})",
        calls.len(),
        total_bytes as f64 / 1024.0,
        parts.join(", "),
    ))
}

/// Connect + handshake + response headers ceiling for an external SOCKS5 stream.
const SOCKS_HEADER_TIMEOUT: Duration = Duration::from_secs(45);
/// Per-chunk idle/stall ceiling while streaming a response body over SOCKS5:
/// aborts dead/stalled sockets in 25 s instead of waiting 60 s, while allowing
/// steady ~10.7 MB `.bin` transfers over slow Tor circuits to finish cleanly.
const SOCKS_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(25);
/// Overall body ceiling for large binary RPCs (e.g. `get_blocks.bin`, `get_output_distribution.bin`).
const SOCKS_BIN_BODY_CAP: Duration = Duration::from_secs(120);

/// Build an HTTP/1.1 POST/GET request for `monerod`'s epee RPC server.
///
/// **CRITICAL — NEVER send `Connection: close` to `monerod`!**
/// In `monero-project/monero`:
/// - `contrib/epee/include/net/http_protocol_handler.inl` sets `m_want_close = true`
///   on `Connection: close` and returns `false` from `handle_recv()` immediately after
///   queuing the async `do_send()` of the response.
/// - `contrib/epee/include/net/abstract_tcp_server2.inl` (`on_terminating()`) has
///   `// if (m_state.socket.wait_write) return;` commented out, so it immediately calls
///   `socket.shutdown(shutdown_both); socket.close();` while multi-MB responses
///   (`/get_blocks.bin` ~10.7 MB, `/get_output_distribution.bin` ~20 MB) are still in
///   the async write queue — truncating the body right at the kernel TCP send-buffer
///   watermark (~600–1200 KB) with `"end of file before message length reached"`.
///
/// Using HTTP/1.1 keep-alive (while closing the fresh stream from the CLIENT side
/// after Hyper finishes reading `Content-Length` bytes) avoids both `monerod`'s
/// premature server-side close AND keep-alive reuse hangs.
fn build_monerod_request(
    method: Method,
    host: &str,
    path: &str,
    body: Vec<u8>,
) -> Result<Request<Full<Bytes>>, String> {
    let content_length = body.len();
    Request::builder()
        .method(method)
        .uri(path)
        .header(hyper::header::HOST, host)
        .header(hyper::header::CONTENT_LENGTH, content_length)
        .header(hyper::header::CONNECTION, "keep-alive")
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| format!("Failed to build request: {e}"))
}

/// Issue a single HTTP/1.1 request to host:port through a fresh SOCKS5h stream
/// (closed client-side after reading `Content-Length`), with phase-aware streaming
/// timeouts and per-phase diagnostics (`conn`, `ttfb`, `body`, bytes received).
#[allow(clippy::too_many_arguments)]
async fn socks_http(
    proxy: &str,
    method: Method,
    host: &str,
    port: u16,
    path: &str,
    body: Vec<u8>,
    size_limit: Option<usize>,
    attempt: u32,
    max_attempts: u32,
) -> Result<Vec<u8>, String> {
    let request = build_monerod_request(method, host, path, body)?;

    let t0 = std::time::Instant::now();
    let header_phase = async {
        let stream = Socks5Stream::connect(proxy, (host, port))
            .await
            .map_err(|e| {
                format!(
                    "SOCKS connect to {host}:{port} via {proxy} failed ({}ms): {e}",
                    t0.elapsed().as_millis()
                )
            })?;
        let connect_ms = t0.elapsed().as_millis();

        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| format!("HTTP handshake failed (conn={}ms): {}", connect_ms, format_error_chain(&e)))?;
        let (conn_err_tx, conn_err_rx) = tokio::sync::oneshot::channel::<String>();
        let conn_task = AbortOnDrop(tokio::spawn(async move {
            if let Err(e) = conn.await {
                let _ = conn_err_tx.send(format_error_chain(&e));
            }
        }));

        let t_req = std::time::Instant::now();
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| {
                format!(
                    "Request failed (conn={}ms, req={}ms): {}",
                    connect_ms,
                    t_req.elapsed().as_millis(),
                    format_error_chain(&e)
                )
            })?;
        let ttfb_ms = t_req.elapsed().as_millis();

        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "HTTP {status} (conn={}ms, ttfb={}ms)",
                connect_ms, ttfb_ms
            ));
        }
        Ok((response, sender, conn_task, conn_err_rx, connect_ms, ttfb_ms))
    };

    let (response, _sender, conn_task, mut conn_err_rx, connect_ms, ttfb_ms) =
        tokio::time::timeout(SOCKS_HEADER_TIMEOUT, header_phase)
            .await
            .map_err(|_| {
                format!(
                    "SOCKS headers to {host}:{port}{path} timed out after {}s",
                    SOCKS_HEADER_TIMEOUT.as_secs()
                )
            })??;

    let t_body = std::time::Instant::now();
    let body_cap = if path.ends_with(".bin") {
        SOCKS_BIN_BODY_CAP
    } else {
        TOR_REQUEST_TIMEOUT
    };
    let body_deadline = tokio::time::Instant::now() + body_cap;
    let mut incoming = response.into_body();
    let mut bytes: Vec<u8> = Vec::new();

    loop {
        let remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "SOCKS body to {host}:{port}{path} timed out after {}s at {:.1} KB (conn={}ms, ttfb={}ms, body={}ms)",
                body_cap.as_secs(),
                bytes.len() as f64 / 1024.0,
                connect_ms,
                ttfb_ms,
                t_body.elapsed().as_millis(),
            ));
        }
        let step_timeout = SOCKS_BODY_IDLE_TIMEOUT.min(remaining);
        match tokio::time::timeout(step_timeout, incoming.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    if let Some(limit) = size_limit {
                        if bytes.len().saturating_add(data.len()) > limit {
                            return Err(format!(
                                "Response body error (limit {limit}): length limit exceeded at {:.1} KB (conn={}ms, ttfb={}ms, body={}ms)",
                                (bytes.len() + data.len()) as f64 / 1024.0,
                                connect_ms,
                                ttfb_ms,
                                t_body.elapsed().as_millis(),
                            ));
                        }
                    }
                    bytes.extend_from_slice(&data);
                }
            }
            Ok(Some(Err(e))) => {
                let lim = size_limit
                    .map(|l| format!(" (limit {l})"))
                    .unwrap_or_default();
                let mut detail = format_error_chain(&e);
                // Yield briefly once if conn_task is about to report its underlying IO error.
                if let Ok(conn_detail) = conn_err_rx.try_recv() {
                    if !detail.contains(&conn_detail) {
                        detail.push_str(" [conn: ");
                        detail.push_str(&conn_detail);
                        detail.push(']');
                    }
                }
                return Err(format!(
                    "Response body error{lim} after {:.1} KB (conn={}ms, ttfb={}ms, body={}ms): {detail}",
                    bytes.len() as f64 / 1024.0,
                    connect_ms,
                    ttfb_ms,
                    t_body.elapsed().as_millis(),
                ));
            }
            Ok(None) => break,
            Err(_) => {
                let body_ms = t_body.elapsed().as_millis();
                if remaining <= SOCKS_BODY_IDLE_TIMEOUT {
                    return Err(format!(
                        "SOCKS body to {host}:{port}{path} timed out after {}s at {:.1} KB (conn={}ms, ttfb={}ms, body={}ms)",
                        body_cap.as_secs(),
                        bytes.len() as f64 / 1024.0,
                        connect_ms,
                        ttfb_ms,
                        body_ms,
                    ));
                }
                return Err(format!(
                    "SOCKS body to {host}:{port}{path} stalled ({}s idle) after {:.1} KB (conn={}ms, ttfb={}ms, body={}ms)",
                    SOCKS_BODY_IDLE_TIMEOUT.as_secs(),
                    bytes.len() as f64 / 1024.0,
                    connect_ms,
                    ttfb_ms,
                    body_ms,
                ));
            }
        }
    }

    let body_ms = t_body.elapsed().as_millis();
    let total_ms = t0.elapsed().as_millis();
    drop(_sender);
    drop(conn_task);

    record_socks_call(SocksCallRecord {
        path: path.to_string(),
        bytes: bytes.len(),
        conn_ms: connect_ms,
        ttfb_ms,
        body_ms,
        total_ms,
        attempt,
        max_attempts,
    });
    if path.ends_with(".bin") || t0.elapsed() >= Duration::from_secs(5) {
        let retry_tag = if attempt > 1 {
            format!(", try={attempt}/{max_attempts}")
        } else {
            String::new()
        };
        log::info!(
            "SOCKS {path} {:.1} KB (conn={}ms, ttfb={}ms, body={}ms{})",
            bytes.len() as f64 / 1024.0,
            connect_ms,
            ttfb_ms,
            body_ms,
            retry_tag,
        );
    }
    Ok(bytes)
}

/// Issue a single HTTP/1.1 request over a fresh Tor stream and return the body.
///
/// Used by both `ArtiTransport::post` (daemon RPC) and the reqwest-replacement
/// GETs (Phase 2). Opens `tor.connect((host, port))`, wraps the `DataStream` in
/// `hyper_util::TokioIo`, performs an HTTP/1.1 handshake, sends the request, and
/// collects the full body (respecting `size_limit` via `Limited`).
pub async fn tor_http(
    tor: &TorClient<PreferredRuntime>,
    method: Method,
    host: &str,
    port: u16,
    path: &str,
    body: Vec<u8>,
    size_limit: Option<usize>,
) -> Result<Vec<u8>, String> {
    let request = build_monerod_request(method, host, path, body)?;

    let exchange = async {
        // Open a stream through Tor. arti dials .onion natively; for clearnet
        // hosts it exits through the Tor network (still no IP leak to the node).
        let stream = tor
            .connect((host, port))
            .await
            .map_err(|e| format!("Tor connect to {host}:{port} failed: {e}"))?;
        http_over_stream(stream, request, size_limit).await
    };

    tokio::time::timeout(TOR_REQUEST_TIMEOUT, exchange)
        .await
        .map_err(|_| format!("Tor request to {host}:{port} timed out"))?
}

/// GET a URL over Tor, with TLS when the scheme is `https`. Returns the response
/// body. Used by Phase 2 to route the nodes.json and price-history fetches off
/// clearnet. Note: some CDNs/APIs block Tor exit nodes — callers MUST treat a
/// failure as "degrade gracefully" (cached nodes, live-tick chart), never fatal.
pub async fn tor_get(tor: &TorClient<PreferredRuntime>, url: &str) -> Result<Vec<u8>, String> {
    tor_get_with_headers(tor, url, &[]).await
}

/// `tor_get` with a hard response-size cap enforced DURING body collection (via
/// `http_body_util::Limited`), so an oversized/hostile response is aborted mid-stream
/// rather than fully buffered then rejected. Used by the OTA updater (manifest/archive).
pub async fn tor_get_capped(
    tor: &TorClient<PreferredRuntime>,
    url: &str,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let (https, host, port, path) = parse_url(url)?;
    let exchange = async {
        let stream = tor
            .connect((host.as_str(), port))
            .await
            .map_err(|e| format!("Tor connect to {host}:{port} failed: {e}"))?;
        http_get_over(stream, https, &host, &path, &[], Some(limit)).await
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| format!("Tor GET to {host} timed out after {}s", timeout.as_secs()))?
}

/// `socks_get` with the same during-collection size cap as `tor_get_capped`.
pub async fn socks_get_capped(
    proxy: &str,
    url: &str,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let (https, host, port, path) = parse_url(url)?;
    let exchange = async {
        let stream = Socks5Stream::connect(proxy, (host.as_str(), port))
            .await
            .map_err(|e| format!("SOCKS connect to {host}:{port} via {proxy} failed: {e}"))?;
        http_get_over(stream, https, &host, &path, &[], Some(limit)).await
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| format!("SOCKS GET to {host} timed out after {}s", timeout.as_secs()))?
}

/// General HTTP/HTTPS request over Arti Tor supporting any HTTP method (GET/POST/PUT/DELETE),
/// custom headers, request body, and response size cap. Returns `(status_code, body_bytes)`.
pub async fn tor_request_with_headers(
    tor: &TorClient<PreferredRuntime>,
    method: Method,
    url: &str,
    body: Vec<u8>,
    extra_headers: &[(String, String)],
    limit: Option<usize>,
) -> Result<(u16, Vec<u8>), String> {
    let (status, _headers, bytes) =
        tor_request_full(tor, method, url, body, extra_headers, limit).await?;
    Ok((status, bytes))
}

/// Full HTTP/HTTPS request over Arti Tor supporting any HTTP method, binary request bodies,
/// request headers, response size cap, and normalized lowercase response headers.
/// Never touches `build_monerod_request` / `tor_http` (`Connection: keep-alive` on `monerod`).
pub async fn tor_request_full(
    tor: &TorClient<PreferredRuntime>,
    method: Method,
    url: &str,
    body: Vec<u8>,
    extra_headers: &[(String, String)],
    limit: Option<usize>,
) -> Result<(u16, std::collections::HashMap<String, String>, Vec<u8>), String> {
    tor_request_full_with_timeout(tor, method, url, body, extra_headers, limit, TOR_REQUEST_TIMEOUT)
        .await
}

pub async fn tor_request_full_with_timeout(
    tor: &TorClient<PreferredRuntime>,
    method: Method,
    url: &str,
    body: Vec<u8>,
    extra_headers: &[(String, String)],
    limit: Option<usize>,
    timeout: Duration,
) -> Result<(u16, std::collections::HashMap<String, String>, Vec<u8>), String> {
    let (https, host, port, path) = parse_url(url)?;
    let request = build_tor_web_request(method, &host, &path, body, extra_headers)?;
    let exchange = async {
        let stream = tor
            .connect((host.as_str(), port))
            .await
            .map_err(|e| format!("Tor connect to {host}:{port} failed: {e}"))?;
        if https {
            let server_name = ServerName::try_from(host.clone())
                .map_err(|_| format!("invalid TLS server name: {host}"))?;
            let tls_stream = tls_connector()
                .connect(server_name, stream)
                .await
                .map_err(|e| format!("TLS handshake with {host} failed: {e}"))?;
            http_over_stream_full(tls_stream, request, limit).await
        } else {
            http_over_stream_full(stream, request, limit).await
        }
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| format!("Tor request to {host} timed out"))?
}

fn build_tor_web_request(
    method: Method,
    host: &str,
    path: &str,
    body: Vec<u8>,
    extra_headers: &[(String, String)],
) -> Result<Request<Full<Bytes>>, String> {
    let needs_len =
        !body.is_empty() || matches!(method, Method::POST | Method::PUT | Method::PATCH);
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(hyper::header::HOST, host)
        .header(
            hyper::header::USER_AGENT,
            concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")),
        )
        .header(hyper::header::CONNECTION, "close");
    if needs_len {
        builder = builder.header(hyper::header::CONTENT_LENGTH, body.len());
    }
    let mut has_ct = false;
    for (k, v) in extra_headers {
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
        if k.eq_ignore_ascii_case("content-type") {
            has_ct = true;
        }
        if let (Ok(name), Ok(val)) = (
            hyper::header::HeaderName::from_bytes(k.as_bytes()),
            hyper::header::HeaderValue::from_str(v),
        ) {
            builder = builder.header(name, val);
        }
    }
    if !body.is_empty() && !has_ct && std::str::from_utf8(&body).is_ok() {
        let trimmed = body.iter().copied().find(|b| !b.is_ascii_whitespace());
        if matches!(trimmed, Some(b'{') | Some(b'[')) {
            builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
        }
    }
    builder
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| format!("Failed to build request: {e}"))
}

/// Drive a single HTTP/1.1 request over any byte stream and return
/// `(status_code, lowercase_headers, bytes)` without failing on non-2xx HTTP responses
/// (so `ros_native_fetch` preserves exact 4xx/5xx status codes, error bodies, and headers).
async fn http_over_stream_full<S>(
    stream: S,
    request: Request<Full<Bytes>>,
    size_limit: Option<usize>,
) -> Result<(u16, std::collections::HashMap<String, String>, Vec<u8>), String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| format!("HTTP handshake failed: {e}"))?;
    let conn_task = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| format!("Request failed: {e}"))?;
    let status = response.status().as_u16();
    let mut headers = std::collections::HashMap::new();
    for (name, val) in response.headers() {
        if let Ok(v) = val.to_str() {
            let key = name.as_str().to_ascii_lowercase();
            headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(v);
                })
                .or_insert_with(|| v.to_string());
        }
    }
    let incoming = response.into_body();
    let result = match size_limit {
        Some(limit) => Limited::new(incoming, limit)
            .collect()
            .await
            .map_err(|e| format!("Response body error (limit {limit}): {e}")),
        None => incoming
            .collect()
            .await
            .map_err(|e| format!("Response body error: {e}")),
    };
    drop(conn_task);
    Ok((status, headers, result?.to_bytes().to_vec()))
}

/// Like `tor_get` but attaches caller-supplied request headers (e.g. a DoH
/// `Accept: application/dns-message`). Same graceful-degradation contract.
pub async fn tor_get_with_headers(
    tor: &TorClient<PreferredRuntime>,
    url: &str,
    extra_headers: &[(&str, &str)],
) -> Result<Vec<u8>, String> {
    let (https, host, port, path) = parse_url(url)?;
    let exchange = async {
        let stream = tor
            .connect((host.as_str(), port))
            .await
            .map_err(|e| format!("Tor connect to {host}:{port} failed: {e}"))?;
        http_get_over(stream, https, &host, &path, extra_headers, None).await
    };
    tokio::time::timeout(TOR_REQUEST_TIMEOUT, exchange)
        .await
        .map_err(|_| format!("Tor GET to {host} timed out"))?
}

/// GET a URL through an external SOCKS5 proxy (custom/Whonix mode). `.onion`
/// targets are passed to the proxy for REMOTE resolution (SOCKS5h). Same
/// graceful-degradation contract as `tor_get`.
pub async fn socks_get(proxy: &str, url: &str) -> Result<Vec<u8>, String> {
    socks_get_with_headers(proxy, url, &[]).await
}

/// Like `socks_get` but attaches caller-supplied request headers (DoH `Accept`).
pub async fn socks_get_with_headers(
    proxy: &str,
    url: &str,
    extra_headers: &[(&str, &str)],
) -> Result<Vec<u8>, String> {
    let (https, host, port, path) = parse_url(url)?;
    let exchange = async {
        let stream = Socks5Stream::connect(proxy, (host.as_str(), port))
            .await
            .map_err(|e| format!("SOCKS connect to {host}:{port} via {proxy} failed: {e}"))?;
        http_get_over(stream, https, &host, &path, extra_headers, None).await
    };
    tokio::time::timeout(TOR_REQUEST_TIMEOUT, exchange)
        .await
        .map_err(|_| format!("SOCKS GET to {host} timed out"))?
}

/// Issue a GET over an already-connected byte stream, wrapping in TLS first when
/// the scheme is https. Shared by `tor_get` (arti DataStream) and `socks_get`
/// (SOCKS5 stream) — only the stream source differs.
async fn http_get_over<S>(
    stream: S,
    https: bool,
    host: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    limit: Option<usize>,
) -> Result<Vec<u8>, String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(hyper::header::HOST, host)
        // GitHub's API 403s without a User-Agent; harmless for other GETs.
        .header(
            hyper::header::USER_AGENT,
            concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")),
        )
        // No connection reuse — ask the server to close after the response.
        .header(hyper::header::CONNECTION, "close");
    // Caller-supplied headers (e.g. `Accept: application/dns-message` for DoH).
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let request = builder
        .body(Full::new(Bytes::new()))
        .map_err(|e| format!("Failed to build request: {e}"))?;

    if https {
        // SNI / cert validation uses the URL host. Invalid names (IPs,
        // malformed) error out → the caller falls back gracefully.
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| format!("invalid TLS server name: {host}"))?;
        let tls_stream = tls_connector()
            .connect(server_name, stream)
            .await
            .map_err(|e| format!("TLS handshake with {host} failed: {e}"))?;
        http_over_stream(tls_stream, request, limit).await
    } else {
        http_over_stream(stream, request, limit).await
    }
}

/// Drive a single HTTP/1.1 request over any byte stream (plain Tor `DataStream`
/// or a `TlsStream` over one) and return the collected body. The transport-layer
/// stream is the only thing that differs between http/https and clearnet/Tor, so
/// the hyper handshake + request + body collection live here once.
async fn http_over_stream<S>(
    stream: S,
    request: Request<Full<Bytes>>,
    size_limit: Option<usize>,
) -> Result<Vec<u8>, String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| format!("HTTP handshake failed: {e}"))?;

    // The connection future must be driven concurrently while we await the
    // response. Spawn it, and abort it whenever THIS future ends — including when
    // a caller's timeout/watchdog drops it mid-request. Today hyper already closes
    // the connection once the request/body side is dropped (the abandoned_* tests
    // pass without the guard); the guard makes that independent of hyper's
    // internals, so an abandoned download can never keep a slow Tor/SOCKS route busy.
    let conn_task = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await;
    }));

    let response = sender
        .send_request(request)
        .await
        .map_err(|e| format!("Request failed: {e}"))?;

    // monerod returns 200 for RPC (errors ride in the body); for plain GETs a
    // non-2xx (e.g. a CDN 4xx/redirect) means the body is not what we asked for.
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }

    let incoming = response.into_body();
    let result = match size_limit {
        Some(limit) => Limited::new(incoming, limit)
            .collect()
            .await
            .map_err(|e| format!("Response body error (limit {limit}): {e}")),
        None => incoming
            .collect()
            .await
            .map_err(|e| format!("Response body error: {e}")),
    };

    // The guard tears the connection driver down on every exit path.
    drop(conn_task);
    Ok(result?.to_bytes().to_vec())
}

/// Aborts the wrapped task when dropped, so a cancelled request closes its socket.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Process-wide rustls connector, built once from the OS trust store. ring is the
/// crypto provider (enabled by tokio-rustls' default features); we pass it
/// explicitly rather than relying on a globally-installed default provider.
fn tls_connector() -> TlsConnector {
    static CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            let loaded = rustls_native_certs::load_native_certs();
            for cert in loaded.certs {
                let _ = roots.add(cert);
            }
            // Android APEX cert stores can return empty from rustls-native-certs;
            // seed Mozilla's bundled webpki-roots as a reliable pure-Rust fallback.
            if roots.is_empty() || cfg!(target_os = "android") {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
            let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
            let config = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("rustls default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            TlsConnector::from(Arc::new(config))
        })
        .clone()
}

/// Parse an http(s) URL into (is_https, host, port, path-with-query). Defaults
/// port to 443 (https) / 80 (http). Path defaults to "/".
pub fn parse_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "unsupported URL scheme: {}",
            crate::wallet::reqwest_transport::redact_url(url)
        ));
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
        Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() {
        return Err(format!(
            "invalid URL (no host): {}",
            crate::wallet::reqwest_transport::redact_url(url)
        ));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p.parse().map_err(|_| {
                format!(
                    "invalid port in URL: {}",
                    crate::wallet::reqwest_transport::redact_url(url)
                )
            })?;
            (h.to_string(), port)
        }
        None => (authority.to_string(), if https { 443 } else { 80 }),
    };
    Ok((https, host, port, path))
}

/// Parse a node URL into (host, port). Accepts `scheme://host:port`, `host:port`,
/// or bare `host`. Defaults to monerod's standard RPC port 18081.
fn parse_host_port(url: &str) -> Result<(String, u16), InterfaceError> {
    let without_scheme = url.split("://").last().unwrap_or(url);
    // Strip any trailing path.
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    if authority.is_empty() {
        return Err(InterfaceError::InterfaceError(format!(
            "invalid node URL: {}",
            crate::wallet::reqwest_transport::redact_url(url)
        )));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => {
            let port: u16 = port.parse().map_err(|_| {
                InterfaceError::InterfaceError(format!(
                    "invalid port in URL: {}",
                    crate::wallet::reqwest_transport::redact_url(url)
                ))
            })?;
            Ok((host.to_string(), port))
        }
        None => Ok((authority.to_string(), 18081)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request abandoned by a caller's timeout must close its connection — the
    /// node side must see EOF, not keep streaming into a detached driver.
    /// The ticket's case: the node is mid-way through a big response when the
    /// caller gives up. The connection must close, not keep downloading the rest.
    #[tokio::test]
    async fn abandoned_download_closes_the_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (mut srv_rd, mut srv_wr) = tokio::io::split(server);
        let request = Request::builder()
            .method(Method::POST)
            .uri("/get_blocks.bin")
            .header(hyper::header::HOST, "node.onion")
            .body(Full::new(Bytes::from_static(b"x")))
            .unwrap();
        // The "node": read the request, announce 50 MB, then trickle the body forever.
        let node = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let _ = srv_rd.read(&mut buf).await;
            srv_wr
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 52428800\r\n\r\n")
                .await
                .unwrap();
            let chunk = vec![0u8; 1024];
            let mut sent = 0usize;
            loop {
                match tokio::time::timeout(Duration::from_secs(2), srv_wr.write_all(&chunk)).await {
                    Ok(Ok(())) => sent += chunk.len(),
                    Ok(Err(_)) => return (true, sent),    // peer closed: the download stopped
                    Err(_) => return (false, sent),       // nobody reading, nobody closing: still parked
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let abandoned = tokio::time::timeout(
            Duration::from_millis(300),
            http_over_stream(client, request, None),
        )
        .await;
        assert!(abandoned.is_err(), "the download should still be running at the timeout");
        let (closed, sent) = tokio::time::timeout(Duration::from_secs(10), node).await.unwrap().unwrap();
        assert!(sent > 0, "the body had started streaming");
        assert!(closed, "the abandoned download kept its connection open");
    }

    #[tokio::test]
    async fn abandoned_request_closes_the_connection() {
        use tokio::io::AsyncReadExt;
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let request = Request::builder()
            .method(Method::POST)
            .uri("/get_blocks.bin")
            .header(hyper::header::HOST, "node.onion")
            .body(Full::new(Bytes::from_static(b"x")))
            .unwrap();
        // The "node" reads the request and never answers; the caller gives up.
        let abandoned = tokio::time::timeout(
            Duration::from_millis(100),
            http_over_stream(client, request, None),
        )
        .await;
        assert!(abandoned.is_err(), "the request should still be pending at the timeout");
        // Drain whatever the client wrote; the next read must hit EOF (connection gone).
        let mut buf = vec![0u8; 4096];
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match server.read(&mut buf).await {
                    Ok(0) | Err(_) => break true,
                    Ok(_) => continue,
                }
            }
        })
        .await;
        assert_eq!(closed, Ok(true), "the abandoned connection stayed open");
    }

    #[test]
    fn parses_host_and_port() {
        assert_eq!(
            parse_host_port("http://node.example:18089").unwrap(),
            ("node.example".into(), 18089)
        );
        assert_eq!(
            parse_host_port("node.example:18081").unwrap(),
            ("node.example".into(), 18081)
        );
        assert_eq!(
            parse_host_port("xmrtoaddr.onion").unwrap(),
            ("xmrtoaddr.onion".into(), 18081)
        );
        assert_eq!(
            parse_host_port("https://abc.onion:443/foo").unwrap(),
            ("abc.onion".into(), 443)
        );
        assert!(parse_host_port("http://").is_err());
    }

    #[test]
    fn parses_urls() {
        assert_eq!(
            parse_url("https://raw.githubusercontent.com/a/b/nodes.json").unwrap(),
            (
                true,
                "raw.githubusercontent.com".into(),
                443,
                "/a/b/nodes.json".into()
            )
        );
        assert_eq!(
            parse_url("https://api.kraken.com/0/public/OHLC?pair=XMRUSD&interval=1").unwrap(),
            (
                true,
                "api.kraken.com".into(),
                443,
                "/0/public/OHLC?pair=XMRUSD&interval=1".into()
            )
        );
        assert_eq!(
            parse_url("http://example.com").unwrap(),
            (false, "example.com".into(), 80, "/".into())
        );
        assert_eq!(
            parse_url("https://host.tld:8443/x").unwrap(),
            (true, "host.tld".into(), 8443, "/x".into())
        );
        assert!(parse_url("ftp://x").is_err());
        assert!(parse_url("https://").is_err());
    }

    #[test]
    fn socks_batch_summary_formats_single_and_multi_rpc_batches() {
        let single = vec![SocksCallRecord {
            path: "/get_blocks.bin".into(),
            bytes: 10 * 1024 * 1024,
            conn_ms: 468,
            ttfb_ms: 641,
            body_ms: 41404,
            total_ms: 42513,
            attempt: 2,
            max_attempts: 3,
        }];
        assert_eq!(
            format_socks_batch_summary(&single).unwrap(),
            "/get_blocks.bin 10240.0 KB (conn=468ms, ttfb=641ms, body=41404ms, try=2/3)"
        );

        let multi = vec![
            SocksCallRecord {
                path: "/get_blocks_by_height.bin".into(),
                bytes: 102_400,
                conn_ms: 500,
                ttfb_ms: 600,
                body_ms: 900,
                total_ms: 2000,
                attempt: 1,
                max_attempts: 3,
            },
            SocksCallRecord {
                path: "/gettransactions".into(),
                bytes: 307_200,
                conn_ms: 450,
                ttfb_ms: 800,
                body_ms: 1750,
                total_ms: 3000,
                attempt: 1,
                max_attempts: 3,
            },
            SocksCallRecord {
                path: "/gettransactions".into(),
                bytes: 204_800,
                conn_ms: 450,
                ttfb_ms: 700,
                body_ms: 1350,
                total_ms: 2500,
                attempt: 1,
                max_attempts: 3,
            },
            SocksCallRecord {
                path: "/get_o_indexes.bin".into(),
                bytes: 102,
                conn_ms: 500,
                ttfb_ms: 500,
                body_ms: 0,
                total_ms: 1000,
                attempt: 1,
                max_attempts: 3,
            },
        ];
        assert_eq!(
            format_socks_batch_summary(&multi).unwrap(),
            "4 RPCs · 600.1 KB (/get_blocks_by_height.bin×1 100.0 KB 2.0s, /gettransactions×2 500.0 KB 5.5s, /get_o_indexes.bin×1 0.1 KB 1.0s)"
        );
    }

    #[test]
    fn error_chain_includes_nested_source() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("error reading a body from connection")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let err = Outer(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "unexpected eof",
        ));
        assert_eq!(
            format_error_chain(&err),
            "error reading a body from connection: unexpected eof"
        );
    }

    #[test]
    fn monerod_requests_never_send_connection_close() {
        // Guard against monerod epee `on_terminating()` truncating multi-MB responses
        // when the client sends `Connection: close` (abstract_tcp_server2.inl:829).
        let req = build_monerod_request(
            Method::POST,
            "example.onion",
            "/get_blocks.bin",
            vec![1, 2, 3],
        )
        .unwrap();
        let conn = req
            .headers()
            .get(hyper::header::CONNECTION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_ne!(conn.to_ascii_lowercase(), "close");
        assert_eq!(conn, "keep-alive");
    }

    #[tokio::test]
    async fn http_over_stream_full_preserves_4xx_status_headers_and_binary_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, mut server) = tokio::io::duplex(16 * 1024);
        let extra = vec![
            ("X-Order-Secret".to_string(), "sec-123".to_string()),
            ("Content-Type".to_string(), "multipart/form-data; boundary=xyz".to_string()),
        ];
        let raw_binary = vec![0x89, b'P', b'N', b'G', 0x00, 0xff, 0x7b];
        let req = build_tor_web_request(
            Method::POST,
            "api.example.onion",
            "/v2/upload",
            raw_binary.clone(),
            &extra,
        )
        .unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let n = server.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]);
            assert!(head.contains("POST /v2/upload HTTP/1.1"));
            assert!(head.to_ascii_lowercase().contains("x-order-secret: sec-123"));
            assert!(head
                .to_ascii_lowercase()
                .contains("content-type: multipart/form-data; boundary=xyz"));
            assert!(head.to_ascii_lowercase().contains("content-length: 7"));
            let body_json = br#"{"error":"rate_limited"}"#;
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 17\r\nETag: \"v1\"\r\nContent-Length: {}\r\n\r\n",
                body_json.len()
            );
            server.write_all(resp.as_bytes()).await.unwrap();
            server.write_all(body_json).await.unwrap();
        });

        let (status, headers, body) = http_over_stream_full(client, req, Some(1024))
            .await
            .unwrap();
        srv.await.unwrap();
        assert_eq!(status, 429);
        assert_eq!(headers.get("retry-after").map(String::as_str), Some("17"));
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(headers.get("etag").map(String::as_str), Some("\"v1\""));
        assert_eq!(body, br#"{"error":"rate_limited"}"#);
    }

    /// Live smoke test against a known monero .onion node. Ignored by default
    /// (needs network + a bootstrapped Tor); run explicitly:
    ///   cargo test -p ripley-terminal arti_onion_get_info -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn arti_onion_get_info() {
        use arti_client::{TorClient, TorClientConfig};
        use monero_daemon_rpc::prelude::ProvidesBlockchainMeta;
        let tor = TorClient::create_bootstrapped(TorClientConfig::default())
            .await
            .expect("tor bootstrap");
        // Real mainnet.tor nodes from resources/nodes.json. Individual hidden
        // services go up and down, so try several and pass if ANY one answers —
        // this validates the full stack (onion dial → HTTP → parse), not a
        // specific node's uptime.
        let nodes = [
            "cakexmrl7bonq7ovjka5kuwuyd3f7qnkz6z6s6dmsy3uckwra7bvggyd.onion:18081",
            "sfprpc2fws6ltnq4hyr7lvpul3nank5layd7q7tyc5h4gy4h77gtabad.onion:18089",
            "plowsof3t5hogddwabaeiyrno25efmzfxyro2vligremt7sxpsclfaid.onion:18089",
            "xqnnz2xmlmtpy2p4cm4cphg2elkwu5oob7b7so5v4wwgt44p6vbx5ryd.onion:18089",
            "zu3oyzi45x3ul24sncs4245nlpz76jzizm36tvrkfvq2r33azzjv5syd.onion:18089",
        ];
        let mut last_err = String::new();
        for url in nodes {
            match ArtiTransport::connect(tor.clone(), url.to_string()).await {
                Ok(daemon) => match daemon.latest_block_number().await {
                    Ok(height) => {
                        println!("✅ {url} height = {height}");
                        assert!(height > 3_000_000);
                        return;
                    }
                    Err(e) => last_err = format!("{url}: height err {e:?}"),
                },
                Err(e) => last_err = format!("{url}: connect err {e:?}"),
            }
            println!("…{url} unreachable, trying next");
        }
        panic!("no onion node reachable; last error: {last_err}");
    }

    /// Live Whonix/Docker SOCKS5 smoke test exercising Ripley's actual `SocksTransport`
    /// + `bulk_scannable_blocks_trusting_node_greedy` against a real `.onion` `monerod` node.
    ///
    /// Example with an ephemeral Docker Tor container:
    ///   docker run -d --name ripley-whonix-tor -p 127.0.0.1:19050:9050 alpine:3.21 \
    ///     sh -c 'apk add --no-cache tor >/dev/null && exec tor --SocksPort 0.0.0.0:9050 --DataDirectory /tmp/tor'
    ///   SOCKS_PROXY=127.0.0.1:19050 MONERO_NODE=http://plowsof3t5hogddwabaeiyrno25efmzfxyro2vligremt7sxpsclfaid.onion:18089 \
    ///     cargo test --lib socks_onion_bulk_smoke -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn socks_onion_bulk_smoke() {
        use monero_daemon_rpc::prelude::ProvidesBlockchainMeta;
        let proxy = std::env::var("SOCKS_PROXY").unwrap_or_else(|_| "127.0.0.1:19050".to_string());
        let node = std::env::var("MONERO_NODE").unwrap_or_else(|_| {
            "http://plowsof3t5hogddwabaeiyrno25efmzfxyro2vligremt7sxpsclfaid.onion:18089".to_string()
        });
        let batches: usize = std::env::var("SYNC_BATCHES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let hint: usize = std::env::var("BATCH_HINT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50);

        let daemon = SocksTransport::connect(proxy.clone(), node.clone())
            .await
            .expect("SOCKS connect to .onion monerod");
        let tip = daemon.latest_block_number().await.expect("latest_block_number");
        println!("✅ Connected via SOCKS5 {proxy} -> {node} (tip={tip})");

        let mut start = std::env::var("START_HEIGHT")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(3_795_884);
        let t_all = std::time::Instant::now();
        let mut total_blocks = 0usize;

        for i in 1..=batches {
            reset_socks_batch_stats();
            let t0 = std::time::Instant::now();
            let (blocks, ignored) = daemon
                .bulk_scannable_blocks_trusting_node_greedy(start, tip, hint)
                .await
                .unwrap_or_else(|e| panic!("batch {i} failed at {start}: {e:?}"));
            let ms = t0.elapsed().as_millis().max(1);
            let bps = blocks.len() as f64 / (ms as f64 / 1000.0);
            let summary = take_socks_batch_summary().unwrap_or_default();
            println!(
                "  batch {i}/{batches}: {} blocks ({}-{}) in {}ms ({:.1} blk/s, ignored_limit={}) · {}",
                blocks.len(),
                start,
                start + blocks.len() - 1,
                ms,
                bps,
                ignored,
                summary,
            );
            assert!(!blocks.is_empty());
            total_blocks += blocks.len();
            start += blocks.len();
        }
        let all_s = t_all.elapsed().as_secs_f64().max(0.001);
        println!(
            "🎉 Total: {total_blocks} blocks in {:.1}s ({:.1} blk/s)",
            all_s,
            total_blocks as f64 / all_s,
        );
    }
}
