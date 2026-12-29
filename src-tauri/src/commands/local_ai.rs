//! Native Local AI for RipleyOS.
//!
//! The hosted renderer gets a deliberately narrow surface: two fixed, revision-
//! pinned GGUF models; download/status/load/complete/remove/clear. It cannot pass a
//! URL, executable, or filesystem path. On macOS llama.cpp runs through Metal,
//! avoiding WKWebView's missing WebGPU support and keeping the model resident
//! between turns.

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use encoding_rs::UTF_8;
use llama_cpp_2::{
    context::params::LlamaContextParams,
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{params::LlamaModelParams, AddBos, LlamaChatMessage, LlamaModel},
    sampling::LlamaSampler,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use tokio::io::AsyncWriteExt;

const FREE_ID: &str = "Qwen3.5-2B-q4f16_1-MLC";
const PRO_ID: &str = "Qwen3.5-4B-q4f16_1-MLC";
const CONTEXT_TOKENS: u32 = 4096;

struct ModelSpec {
    id: &'static str,
    filename: &'static str,
    url: &'static str,
    bytes: u64,
    sha256: &'static str,
}

const MODELS: &[ModelSpec] = &[
    ModelSpec {
        id: FREE_ID,
        filename: "qwen3.5-2b-q4_k_m.gguf",
        url: "https://huggingface.co/bartowski/Qwen_Qwen3.5-2B-GGUF/resolve/aa8fd585135c95b4e77a2aa2323d538026abb722/Qwen_Qwen3.5-2B-Q4_K_M.gguf",
        bytes: 1_315_634_944,
        sha256: "1e277e5d06f17a145fc0d6b1c152a0bcc6323ac2f87f1bacdbb85c71c8660e24",
    },
    ModelSpec {
        id: PRO_ID,
        filename: "qwen3.5-4b-q4_k_m.gguf",
        url: "https://huggingface.co/bartowski/Qwen_Qwen3.5-4B-GGUF/resolve/3516418eb75fd2cdf56058f112b403ff47020775/Qwen_Qwen3.5-4B-Q4_K_M.gguf",
        bytes: 2_856_936_480,
        sha256: "2c08bf55fdde0b2e4bd52fa7dc6d49150e83eac997910cf014b7221c172a4b20",
    },
];

fn spec(id: &str) -> Result<&'static ModelSpec, String> {
    MODELS
        .iter()
        .find(|model| model.id == id)
        .ok_or_else(|| "unknown Local AI model id".to_string())
}

fn model_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let path = crate::paths::data_dir(app)?.join("local-ai");
    crate::paths::ensure_app_subdir(&path)
        .map_err(|e| format!("create Local AI directory: {e}"))?;
    Ok(path)
}

fn model_path(app: &AppHandle, model: &ModelSpec) -> Result<PathBuf, String> {
    Ok(model_dir(app)?.join(model.filename))
}

fn installed(path: &Path, model: &ModelSpec) -> bool {
    crate::paths::open_confined_read(path)
        .and_then(|(file, _)| {
            file.metadata()
                .map(|meta| meta.is_file() && meta.len() == model.bytes)
                .map_err(|e| e.to_string())
        })
        .unwrap_or(false)
}

/// Rewind and SHA-256 hash an already-opened partial model handle, verify size &
/// digest, then atomically promote `part -> target` via `promote_confined_file_under`
/// (keeping the opened handle alive across `renameat` on Unix so neither parent nor
/// inode can be swapped before rename!).
pub(crate) fn verify_and_promote_model_file(
    portable_root: Option<&Path>,
    part: &Path,
    target: &Path,
    mut file: fs::File,
    expected_id: crate::paths::FileIdentity,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<(), String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("rewind partial model: {e}"))?;
    let mut digest = Sha256::new();
    let mut buf = vec![0_u8; 1024 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("hash partial model: {e}"))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| "model size overflow during verification".to_string())?;
        digest.update(&buf[..n]);
    }
    let actual_hash = hex::encode(digest.finalize());

    if total != expected_bytes || actual_hash != expected_sha256 {
        drop(file);
        let _ = if let Some(root) = portable_root {
            crate::paths::remove_confined_file_under(root, part)
        } else {
            crate::paths::remove_confined_file(part)
        };
        return Err(format!(
            "download verification failed (expected {expected_bytes} bytes and {expected_sha256}, got {total} bytes and {actual_hash})"
        ));
    }

    crate::paths::promote_confined_file_under(portable_root, part, target, file, expected_id)
}

struct NativeRuntime {
    // Drop the model before the process-wide backend.
    model: Option<LlamaModel>,
    model_id: Option<String>,
    backend: Option<LlamaBackend>,
}

impl NativeRuntime {
    /// Lazily initialize llama.cpp (and Metal/GPU probe) on first Local AI use
    /// instead of blocking cold app startup in `.setup()`.
    fn ensure_backend(&mut self) -> Result<&LlamaBackend, String> {
        if self.backend.is_none() {
            let mut backend =
                LlamaBackend::init().map_err(|e| format!("initialize llama.cpp: {e}"))?;
            backend.void_logs();
            self.backend = Some(backend);
        }
        self.backend
            .as_ref()
            .ok_or_else(|| "Local AI backend unavailable".to_string())
    }
}

pub struct NativeLocalAiState {
    runtime: Mutex<NativeRuntime>,
    download: tokio::sync::Mutex<()>,
}

impl NativeLocalAiState {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            runtime: Mutex::new(NativeRuntime {
                model: None,
                model_id: None,
                backend: None,
            }),
            download: tokio::sync::Mutex::new(()),
        })
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeLocalAiStatus {
    model_id: String,
    installed: bool,
    loaded: bool,
    bytes: u64,
    downloaded_bytes: u64,
    downloading: bool,
    runtime: String,
    accelerated: bool,
}

fn default_runtime_label() -> (String, bool) {
    #[cfg(target_os = "macos")]
    {
        ("llama.cpp · Metal".to_string(), true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        ("llama.cpp · CPU".to_string(), false)
    }
}

fn runtime_label(backend: &LlamaBackend) -> (String, bool) {
    #[cfg(target_os = "macos")]
    {
        let accelerated = backend.supports_gpu_offload();
        (
            if accelerated {
                "llama.cpp · Metal"
            } else {
                "llama.cpp · CPU"
            }
            .to_string(),
            accelerated,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        ("llama.cpp · CPU".to_string(), false)
    }
}

#[tauri::command]
pub async fn local_ai_status(
    app: AppHandle,
    state: State<'_, NativeLocalAiState>,
    model_id: String,
) -> Result<NativeLocalAiStatus, String> {
    let model = spec(&model_id)?;
    let path = model_path(&app, model)?;
    let downloading = state.download.try_lock().is_err();
    // The runtime mutex is held for the whole of a load or generation. Take it
    // on the blocking pool — parking an async worker for seconds would starve
    // the IPC executor when the UI polls status during a turn.
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<NativeLocalAiState>();
        let runtime = state
            .runtime
            .lock()
            .map_err(|_| "Local AI runtime lock poisoned".to_string())?;
        let (label, accelerated) = runtime
            .backend
            .as_ref()
            .map(runtime_label)
            .unwrap_or_else(default_runtime_label);
        let is_installed = installed(&path, model);
        let downloaded_bytes = if is_installed {
            model.bytes
        } else {
            crate::paths::open_confined_read(&path.with_extension("gguf.part"))
                .and_then(|(file, _)| {
                    file.metadata()
                        .map(|meta| meta.len().min(model.bytes))
                        .map_err(|e| e.to_string())
                })
                .unwrap_or(0)
        };
        Ok(NativeLocalAiStatus {
            model_id,
            installed: is_installed,
            loaded: runtime.model_id.as_deref() == Some(model.id) && runtime.model.is_some(),
            bytes: model.bytes,
            downloaded_bytes,
            downloading,
            runtime: label,
            accelerated,
        })
    })
    .await
    .map_err(|e| format!("native status task failed: {e}"))?
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadProgress {
    model_id: String,
    received_bytes: u64,
    total_bytes: u64,
    phase: String,
    text: String,
}

fn emit_progress(
    app: &AppHandle,
    model: &ModelSpec,
    received: u64,
    phase: &str,
    text: impl Into<String>,
) {
    let _ = app.emit(
        "local-ai-progress",
        DownloadProgress {
            model_id: model.id.to_string(),
            received_bytes: received,
            total_bytes: model.bytes,
            phase: phase.to_string(),
            text: text.into(),
        },
    );
}

async fn download_client(app: &AppHandle, allow_clearnet: bool) -> Result<reqwest::Client, String> {
    let mode = crate::wallet::scanner::read_routing_mode(app);
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("ripley-terminal/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60 * 60))
        // Large Hugging Face/Xet responses have occasionally ended with an h2
        // body decoder error. HTTP/1.1 plus Range retries is slower to connect
        // but much more resilient for multi-gigabyte model artifacts.
        .http1_only();
    match mode.as_str() {
        "tor" if !allow_clearnet => {
            return Err(
                "Native model download needs explicit permission to use clearnet while Tor routing is active."
                    .into(),
            );
        }
        "custom" => {
            let proxy = crate::wallet::scanner::read_proxy_address(app);
            if proxy.trim().is_empty() {
                return Err("Custom routing is selected but no proxy is configured.".into());
            }
            let normalized = crate::commands::system::normalize_socks5h_proxy(&proxy);
            builder = builder.proxy(reqwest::Proxy::all(&normalized).map_err(|e| e.to_string())?);
        }
        _ => {}
    }
    builder.build().map_err(|e| e.to_string())
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    let total = total.parse().ok()?;
    (start <= end && end < total).then_some((start, end, total))
}

fn validate_download_response(
    response: &reqwest::Response,
    offset: u64,
    expected_total: u64,
) -> Result<(), String> {
    if offset == 0 {
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!(
                "model server returned {} for a full download",
                response.status()
            ));
        }
        if let Some(length) = response.content_length() {
            if length != expected_total {
                return Err(format!(
                    "model size mismatch before download: expected {expected_total}, got {length}"
                ));
            }
        }
        return Ok(());
    }

    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(format!(
            "model server did not honor resume at byte {offset} (returned {})",
            response.status()
        ));
    }
    let header = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range)
        .ok_or_else(|| "model server returned an invalid Content-Range".to_string())?;
    if header.0 != offset || header.2 != expected_total {
        return Err(format!(
            "model resume mismatch: requested byte {offset} of {expected_total}, got bytes {}-{}/{}",
            header.0, header.1, header.2
        ));
    }
    if let Some(length) = response.content_length() {
        let expected_length = header.1 - header.0 + 1;
        if length != expected_length {
            return Err(format!(
                "model resume length mismatch: expected {expected_length}, got {length}"
            ));
        }
    }
    Ok(())
}

fn detailed_reqwest_error(error: &reqwest::Error) -> String {
    use std::error::Error;

    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

async fn confirm_tor_clearnet_download(
    app: &AppHandle,
    allow_clearnet: bool,
) -> Result<(), String> {
    if crate::wallet::scanner::read_routing_mode(app) != "tor" {
        return Ok(());
    }
    if !allow_clearnet {
        return Err(
            "Native model download needs explicit permission to use clearnet while Tor routing is active."
                .into(),
        );
    }
    // The hosted renderer is deliberately untrusted. Its boolean is only a
    // request to show this shell-owned dialog; it can never authorize the
    // privacy downgrade by itself.
    let handle = app.clone();
    let approved = tauri::async_runtime::spawn_blocking(move || {
        handle
            .dialog()
            .message(
                "RipleyOS is using Tor, but the native Local AI model downloader cannot use the bundled Tor transport yet.\n\nDownloading now connects directly to Hugging Face over clearnet and reveals your IP. Prompts and inference still remain on this device.",
            )
            .title("Allow direct Local AI download?")
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Download over clearnet".into(),
                "Cancel".into(),
            ))
            .blocking_show()
    })
    .await
    .map_err(|e| format!("native download confirmation failed: {e}"))?;
    if approved {
        Ok(())
    } else {
        Err("Native model download cancelled.".into())
    }
}

#[tauri::command]
pub async fn local_ai_download(
    app: AppHandle,
    state: State<'_, NativeLocalAiState>,
    model_id: String,
    allow_clearnet: Option<bool>,
) -> Result<NativeLocalAiStatus, String> {
    let model = spec(&model_id)?;
    let _download_guard = state.download.lock().await;
    let target = model_path(&app, model)?;
    if installed(&target, model) {
        drop(_download_guard);
        return local_ai_status(app, state, model_id).await;
    }

    confirm_tor_clearnet_download(&app, allow_clearnet.unwrap_or(false)).await?;
    let part = target.with_extension("gguf.part");
    let client = download_client(&app, allow_clearnet.unwrap_or(false)).await?;

    // Open readable+writable handle via confined `open_confined_rw_append` (O_NOFOLLOW +
    // FileIdentity verification), positioned at end so we can both stream chunks AND rewind+hash
    // the exact same opened handle at promotion time.
    let part_for_open = part.clone();
    let expected_bytes = model.bytes;
    let (std_file, part_id, mut received) = tauri::async_runtime::spawn_blocking(move || {
        let (f, id) = crate::paths::open_confined_rw_append(&part_for_open, false)?;
        let len = f
            .metadata()
            .map_err(|e| format!("stat partial model: {e}"))?
            .len();
        if len > expected_bytes {
            drop(f);
            crate::paths::remove_confined_file(&part_for_open)
                .map_err(|e| format!("discard oversized partial model: {e}"))?;
            let (fresh_f, fresh_id) = crate::paths::open_confined_rw_append(&part_for_open, false)?;
            Ok::<_, String>((fresh_f, fresh_id, 0u64))
        } else {
            Ok::<_, String>((f, id, len))
        }
    })
    .await
    .map_err(|e| format!("open partial model task failed: {e}"))??;

    emit_progress(
        &app,
        model,
        received,
        "downloading",
        if received == 0 {
            "Starting native model download…".to_string()
        } else {
            format!("Resuming {}…", model.filename)
        },
    );
    let mut file = tokio::fs::File::from_std(std_file);
    let mut last_emit = Instant::now();
    let mut reconnects = 0_u32;
    const MAX_RECONNECTS: u32 = 12;
    while received < model.bytes {
        let mut request = client.get(model.url);
        if received > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={received}-"));
        }
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                reconnects += 1;
                if reconnects > MAX_RECONNECTS {
                    return Err(format!(
                        "download model failed after {MAX_RECONNECTS} reconnects: {}. The partial download was preserved.",
                        detailed_reqwest_error(&error)
                    ));
                }
                emit_progress(
                    &app,
                    model,
                    received,
                    "downloading",
                    format!("Connection interrupted. Resuming… ({reconnects}/{MAX_RECONNECTS})"),
                );
                tokio::time::sleep(Duration::from_millis(
                    500 * 2_u64.pow(reconnects.min(4) - 1),
                ))
                .await;
                continue;
            }
        };
        validate_download_response(&response, received, model.bytes)?;

        let mut stream_error = None;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    received = received
                        .checked_add(chunk.len() as u64)
                        .ok_or_else(|| "model size overflow".to_string())?;
                    if received > model.bytes {
                        drop(file);
                        let _ = crate::paths::remove_confined_file(&part);
                        return Err("downloaded model exceeded its pinned size".into());
                    }
                    file.write_all(&chunk)
                        .await
                        .map_err(|e| format!("write model: {e}"))?;
                    if last_emit.elapsed() >= Duration::from_millis(250) {
                        emit_progress(
                            &app,
                            model,
                            received,
                            "downloading",
                            format!("Downloading {}…", model.filename),
                        );
                        last_emit = Instant::now();
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    stream_error = Some(detailed_reqwest_error(&error));
                    break;
                }
            }
        }
        if received == model.bytes {
            break;
        }

        file.flush()
            .await
            .map_err(|e| format!("flush partial model: {e}"))?;
        reconnects += 1;
        if reconnects > MAX_RECONNECTS {
            return Err(format!(
                "download model failed after {MAX_RECONNECTS} reconnects: {}. The partial download was preserved.",
                stream_error.unwrap_or_else(|| "server ended the response early".to_string())
            ));
        }
        emit_progress(
            &app,
            model,
            received,
            "downloading",
            format!("Connection interrupted. Resuming… ({reconnects}/{MAX_RECONNECTS})"),
        );
        tokio::time::sleep(Duration::from_millis(
            500 * 2_u64.pow(reconnects.min(4) - 1),
        ))
        .await;
    }
    file.flush()
        .await
        .map_err(|e| format!("flush model: {e}"))?;
    file.sync_all()
        .await
        .map_err(|e| format!("sync model: {e}"))?;
    let std_file = file.into_std().await;

    emit_progress(
        &app,
        model,
        received,
        "verifying",
        "Verifying model SHA-256…",
    );
    let part_promote = part.clone();
    let target_promote = target.clone();
    let expected_sha256 = model.sha256;
    tauri::async_runtime::spawn_blocking(move || {
        verify_and_promote_model_file(
            crate::paths::portable_root(),
            &part_promote,
            &target_promote,
            std_file,
            part_id,
            expected_bytes,
            expected_sha256,
        )
    })
    .await
    .map_err(|e| format!("verify/promote task failed: {e}"))??;
    emit_progress(
        &app,
        model,
        received,
        "loading",
        "Verified. Loading with llama.cpp…",
    );
    local_ai_load_inner(app.clone(), model_id.clone()).await?;
    emit_progress(&app, model, received, "ready", "Native Local AI ready.");
    drop(_download_guard);
    local_ai_status(app, state, model_id).await
}

/// Resolve the handle-bound load path for `LlamaModel::load_from_file` while keeping
/// `_pinned_file` alive across the load:
/// - Linux: `/proc/self/fd/<fd>` binds llama.cpp directly to the verified inode.
/// - macOS: `/dev/fd/<fd>` binds llama.cpp directly to the verified vnode.
/// - Windows: `open_confined_read_immutable` holds `FILE_SHARE_READ`-only so the
///   canonical path is kernel-enforced immutable and un-renameable across the load.
fn handle_bound_load_path(file: &fs::File, canonical_fallback: &Path) -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let _ = canonical_fallback;
        return Ok(PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd())));
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let _ = canonical_fallback;
        return Ok(PathBuf::from(format!("/dev/fd/{}", file.as_raw_fd())));
    }
    #[cfg(windows)]
    {
        let _ = canonical_fallback;
        let final_path = crate::paths::windows_final_path_for_file(file)?;
        if let Some(root) = crate::paths::portable_root() {
            let expected_dir = root.join("data").join("local-ai");
            if !crate::paths::paths_overlap(&final_path, &expected_dir) {
                return Err(
                    "Refusing to load model whose opened handle resolved outside portable local-ai"
                        .into(),
                );
            }
        }
        return Ok(final_path);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = file;
        Ok(canonical_fallback.to_path_buf())
    }
}

fn ensure_loaded(
    app: &AppHandle,
    runtime: &mut NativeRuntime,
    model: &ModelSpec,
) -> Result<(), String> {
    if runtime.model_id.as_deref() == Some(model.id) && runtime.model.is_some() {
        return Ok(());
    }
    let path = model_path(app, model)?;
    // Keep the verified handle alive for the ENTIRE duration of `LlamaModel::load_from_file`
    // so the loaded bytes are bound directly to the validated file (zero pathname TOCTOU).
    let (pinned_file, _) = crate::paths::open_confined_read_immutable(&path)
        .map_err(|_| "The native Local AI model is not downloaded.".to_string())?;
    let actual_len = pinned_file
        .metadata()
        .map_err(|e| format!("stat native model: {e}"))?
        .len();
    if actual_len != model.bytes {
        return Err("The native Local AI model is incomplete or corrupted.".into());
    }
    let load_path = handle_bound_load_path(&pinned_file, &path)?;

    runtime.model = None;
    runtime.model_id = None;
    let backend = runtime.ensure_backend()?;
    let mut params = LlamaModelParams::default().with_use_mmap(true);
    if backend.supports_gpu_offload() {
        params = params.with_n_gpu_layers(1000);
    }
    let loaded = LlamaModel::load_from_file(backend, &load_path, &params)
        .map_err(|e| format!("load native model: {e}"))?;
    drop(pinned_file);
    runtime.model = Some(loaded);
    runtime.model_id = Some(model.id.to_string());
    Ok(())
}

async fn local_ai_load_inner(app: AppHandle, model_id: String) -> Result<(), String> {
    let model = spec(&model_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<NativeLocalAiState>();
        let mut runtime = state
            .runtime
            .lock()
            .map_err(|_| "Local AI runtime lock poisoned".to_string())?;
        ensure_loaded(&app, &mut runtime, model)
    })
    .await
    .map_err(|e| format!("native model load task failed: {e}"))?
}

#[tauri::command]
pub async fn local_ai_load(app: AppHandle, model_id: String) -> Result<(), String> {
    local_ai_load_inner(app, model_id).await
}

#[derive(Deserialize)]
pub struct NativeChatMessage {
    role: String,
    content: String,
}

/// Per-request sampling from ROS (`LocalAiSampling`). Absent → the agent's defaults (temperature 0.2,
/// frequency penalty 0.3 against JSON loops); the translator sends ~0.1 and no penalty, because a penalty
/// pushes the model off words a faithful translation must repeat. Clamped to sane ranges.
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub struct NativeSampling {
    temperature: f32,
    frequency_penalty: f32,
}

impl NativeSampling {
    const AGENT: NativeSampling = NativeSampling { temperature: 0.2, frequency_penalty: 0.3 };
    fn clamped(self) -> (f32, f32) {
        let t = if self.temperature.is_finite() { self.temperature.clamp(0.0, 1.0) } else { 0.2 };
        let p = if self.frequency_penalty.is_finite() { self.frequency_penalty.clamp(0.0, 1.0) } else { 0.3 };
        (t, p)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeCompletion {
    content: String,
    prompt_tokens: u32,
    completion_tokens: u32,
    prefill_tokens_per_second: f64,
    decode_tokens_per_second: f64,
    total_ms: f64,
}

fn complete_json_end(text: &str) -> bool {
    let Some(start) = text.find('{') else {
        return false;
    };
    let mut depth = 0_i32;
    let mut quoted = false;
    let mut escaped = false;
    for ch in text[start..].chars() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        match ch {
            '"' => quoted = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn generate(
    app: &AppHandle,
    runtime: &mut NativeRuntime,
    model: &ModelSpec,
    messages: Vec<NativeChatMessage>,
    max_tokens: u32,
    sampling: NativeSampling,
) -> Result<NativeCompletion, String> {
    ensure_loaded(app, runtime, model)?;
    let loaded = runtime.model.as_ref().ok_or("native model is not loaded")?;
    let chat = messages
        .into_iter()
        .take(24)
        .map(|m| {
            let role = match m.role.as_str() {
                "system" | "assistant" | "tool" => m.role,
                _ => "user".to_string(),
            };
            let content: String = m.content.chars().take(24_000).collect();
            LlamaChatMessage::new(role, content).map_err(|e| e.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let template = loaded
        .chat_template(None)
        .map_err(|e| format!("read model chat template: {e}"))?;
    let prompt = loaded
        .apply_chat_template(&template, &chat, true)
        .map_err(|e| format!("apply model chat template: {e}"))?;
    let tokens = loaded
        .str_to_token(&prompt, AddBos::Never)
        .map_err(|e| format!("tokenize prompt: {e}"))?;
    let max_tokens = max_tokens.clamp(16, 512);
    if tokens.len() + max_tokens as usize >= CONTEXT_TOKENS as usize {
        return Err(format!(
            "Local AI prompt is too long ({} tokens for a {} token native context).",
            tokens.len(),
            CONTEXT_TOKENS
        ));
    }

    let context_params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(CONTEXT_TOKENS))
        .with_n_batch(CONTEXT_TOKENS);
    let backend = runtime
        .backend
        .as_ref()
        .ok_or_else(|| "Local AI backend is not initialized.".to_string())?;
    let mut context = loaded
        .new_context(backend, context_params)
        .map_err(|e| format!("create native inference context: {e}"))?;
    let mut batch = LlamaBatch::new(tokens.len().max(1), 1);
    batch
        .add_sequence(&tokens, 0, false)
        .map_err(|e| format!("prepare native prompt: {e}"))?;
    let started = Instant::now();
    let prefill_started = Instant::now();
    context
        .decode(&mut batch)
        .map_err(|e| format!("prefill native prompt: {e}"))?;
    let prefill_seconds = prefill_started.elapsed().as_secs_f64().max(0.000_001);

    let (temperature, frequency_penalty) = sampling.clamped();
    let mut sampler = LlamaSampler::chain_simple([
        LlamaSampler::penalties(64, 1.0, frequency_penalty, 0.0),
        LlamaSampler::top_k(40),
        LlamaSampler::top_p(0.9, 1),
        LlamaSampler::temp(temperature),
        LlamaSampler::dist(u32::MAX),
    ]);
    let mut decoder = UTF_8.new_decoder();
    let mut output = String::new();
    let mut position = tokens.len() as i32;
    let decode_started = Instant::now();
    let mut completion_tokens = 0_u32;
    for _ in 0..max_tokens {
        let token = sampler.sample(&context, batch.n_tokens() - 1);
        sampler.accept(token);
        if loaded.is_eog_token(token) {
            break;
        }
        output.push_str(
            &loaded
                .token_to_piece(token, &mut decoder, true, None)
                .map_err(|e| format!("decode native token: {e}"))?,
        );
        completion_tokens += 1;
        if complete_json_end(&output) {
            break;
        }
        batch.clear();
        batch
            .add(token, position, &[0], true)
            .map_err(|e| format!("prepare native token: {e}"))?;
        position += 1;
        context
            .decode(&mut batch)
            .map_err(|e| format!("generate native token: {e}"))?;
    }
    if output.trim().is_empty() {
        return Err("Native Local AI returned an empty response.".into());
    }
    let decode_seconds = decode_started.elapsed().as_secs_f64().max(0.000_001);
    Ok(NativeCompletion {
        content: output,
        prompt_tokens: tokens.len() as u32,
        completion_tokens,
        prefill_tokens_per_second: tokens.len() as f64 / prefill_seconds,
        decode_tokens_per_second: completion_tokens as f64 / decode_seconds,
        total_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

#[tauri::command]
pub async fn local_ai_complete(
    app: AppHandle,
    model_id: String,
    messages: Vec<NativeChatMessage>,
    max_tokens: u32,
    sampling: Option<NativeSampling>,
) -> Result<NativeCompletion, String> {
    let model = spec(&model_id)?;
    let sampling = sampling.unwrap_or(NativeSampling::AGENT);
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<NativeLocalAiState>();
        let mut runtime = state
            .runtime
            .lock()
            .map_err(|_| "Local AI runtime lock poisoned".to_string())?;
        generate(&app, &mut runtime, model, messages, max_tokens, sampling)
    })
    .await
    .map_err(|e| format!("native inference task failed: {e}"))?
}

impl NativeLocalAiState {
    /// Quit: drop the loaded model (its Metal buffers) before the process exits. Otherwise llama.cpp's
    /// Metal device is freed by a C++ static destructor during exit() while the model's residency sets
    /// are still registered, and ggml aborts (SIGABRT in ggml_metal_rsets_free) — a crash on every
    /// quit with a model loaded. Returns false if a generation still held the model after `wait`.
    pub fn shutdown(&self, wait: std::time::Duration) -> bool {
        let until = std::time::Instant::now() + wait;
        loop {
            match self.runtime.try_lock() {
                Ok(mut runtime) => { unload(&mut runtime, None); return true; }
                // a panicked generation left it poisoned: the model can still be dropped
                Err(std::sync::TryLockError::Poisoned(p)) => { unload(&mut p.into_inner(), None); return true; }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= until { return false; }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
    }
}

fn unload(runtime: &mut NativeRuntime, id: Option<&str>) {
    if id.is_none() || runtime.model_id.as_deref() == id {
        runtime.model = None;
        runtime.model_id = None;
    }
}

#[tauri::command]
pub async fn local_ai_remove(
    app: AppHandle,
    state: State<'_, NativeLocalAiState>,
    model_id: String,
) -> Result<(), String> {
    let model = spec(&model_id)?;
    let _download_guard = state.download.lock().await;
    // Blocking pool: acquiring the runtime mutex may wait behind a whole
    // generation, and file removal is sync I/O either way.
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<NativeLocalAiState>();
        {
            let mut runtime = state
                .runtime
                .lock()
                .map_err(|_| "Local AI runtime lock poisoned".to_string())?;
            unload(&mut runtime, Some(model.id));
        }
        let path = model_path(&handle, model)?;
        let part = path.with_extension("gguf.part");
        crate::paths::remove_confined_file(&path)
            .map_err(|e| format!("remove native model: {e}"))?;
        let _ = crate::paths::remove_confined_file(&part);
        Ok(())
    })
    .await
    .map_err(|e| format!("native remove task failed: {e}"))?
}

#[tauri::command]
pub async fn local_ai_clear_all(
    app: AppHandle,
    state: State<'_, NativeLocalAiState>,
) -> Result<(), String> {
    let _download_guard = state.download.lock().await;
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<NativeLocalAiState>();
        {
            let mut runtime = state
                .runtime
                .lock()
                .map_err(|_| "Local AI runtime lock poisoned".to_string())?;
            unload(&mut runtime, None);
        }
        for model in MODELS {
            let path = model_path(&handle, model)?;
            crate::paths::remove_confined_file(&path)
                .map_err(|e| format!("remove native model: {e}"))?;
            let _ = crate::paths::remove_confined_file(&path.with_extension("gguf.part"));
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("native clear task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_revision_and_hash_pinned() {
        for model in MODELS {
            assert!(!model.url.contains("/resolve/main/"));
            assert_eq!(model.sha256.len(), 64);
            assert!(model.bytes > 1_000_000_000);
        }
    }

    #[test]
    fn sampling_is_clamped_and_defaults_to_the_agent() {
        assert_eq!(NativeSampling::AGENT.clamped(), (0.2, 0.3));
        assert_eq!(NativeSampling { temperature: 0.1, frequency_penalty: 0.0 }.clamped(), (0.1, 0.0));
        assert_eq!(NativeSampling { temperature: 9.0, frequency_penalty: -1.0 }.clamped(), (1.0, 0.0));
        assert_eq!(NativeSampling { temperature: f32::NAN, frequency_penalty: f32::INFINITY }.clamped(), (0.2, 0.3));
    }

    #[test]
    fn json_completion_ignores_braces_inside_strings() {
        assert!(!complete_json_end(r#"{"say":"{still open}""#));
        assert!(complete_json_end(
            r#"prefix {"say":"{done}","steps":[]} suffix"#
        ));
    }

    #[test]
    fn parses_valid_content_ranges() {
        assert_eq!(
            parse_content_range("bytes 11119423-2856936479/2856936480"),
            Some((11_119_423, 2_856_936_479, 2_856_936_480))
        );
        assert_eq!(parse_content_range("bytes */2856936480"), None);
        assert_eq!(parse_content_range("bytes 8-7/10"), None);
        assert_eq!(parse_content_range("items 0-9/10"), None);
    }

    #[test]
    fn promote_model_verifies_hash_and_rejects_identity_swap() {
        use std::io::Write;
        let base = std::env::temp_dir().join(format!(
            "ripley-localai-test-{}",
            rand::random::<u64>()
        ));
        let dir = base.join("data/local-ai");
        fs::create_dir_all(&dir).unwrap();
        let root = fs::canonicalize(&base).unwrap();
        let part = root.join("data/local-ai/m.gguf.part");
        let target = root.join("data/local-ai/m.gguf");

        let payload = b"gguf-test-payload";
        let expected_sha = hex::encode(Sha256::digest(payload));

        // Happy path: open_confined_rw_append -> write -> rewind+hash+promote succeeds.
        let (mut f, id) = crate::paths::open_confined_rw_append_under(&root, &part, false).unwrap();
        f.write_all(payload).unwrap();
        f.sync_all().unwrap();
        verify_and_promote_model_file(
            Some(&root),
            &part,
            &target,
            f,
            id,
            payload.len() as u64,
            &expected_sha,
        )
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), payload);
        assert!(!part.exists());

        // Identity swap before promotion must be refused.
        let (mut f2, id2) = crate::paths::open_confined_rw_append_under(&root, &part, false).unwrap();
        f2.write_all(payload).unwrap();
        f2.sync_all().unwrap();
        fs::remove_file(&part).unwrap();
        fs::write(&part, b"swapped").unwrap();
        let err = verify_and_promote_model_file(
            Some(&root),
            &part,
            &target,
            f2,
            id2,
            payload.len() as u64,
            &expected_sha,
        )
        .unwrap_err();
        assert!(err.contains("identity changed"), "unexpected err: {err}");

        // Handle-bound load path stays bound to the exact opened inode even if pathname is swapped!
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let (pinned, _) = crate::paths::open_confined_read_under(&root, &target).unwrap();
            let fd_path = handle_bound_load_path(&pinned, &target).unwrap();
            fs::remove_file(&target).unwrap();
            fs::write(&target, b"evil-replacement").unwrap();
            let read_via_fd = fs::read(&fd_path).unwrap();
            assert_eq!(read_via_fd, payload);
            drop(pinned);
        }

        let _ = fs::remove_dir_all(&base);
    }
}
