//! Host environment traits decoupling `ripley-wallet-core` from any specific runtime
//! (Tauri desktop, Android JNI, or browser `wasm32` Web Worker).
//!
//! Keeping these traits broad and explicit ensures core wallet logic never touches
//! `tauri::AppHandle`, host filesystems, OS keyrings, or browser globals directly.

use core::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

/// Wall-clock milliseconds since UNIX epoch (used for timestamps, signing-ticket TTLs,
/// and sync rate calculations).
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Cryptographically secure randomness supplied by the host OS or browser WebCrypto.
pub trait Rng: Send + Sync {
    fn fill_bytes(&self, dest: &mut [u8]) -> Result<(), String>;
}

/// Encrypted key-value / blob persistence supplied by the host (OS filesystem,
/// Android encrypted prefs, or browser IndexedDB). Core only hands ciphertext across
/// this boundary.
pub trait Store: Send + Sync {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, String>>;
    fn put<'a>(&'a self, key: &'a str, value: Vec<u8>) -> BoxFuture<'a, Result<(), String>>;
    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), String>>;
}

/// HTTP POST transport for blockchain daemon RPCs (Tor `ArtiTransport`, `reqwest`,
/// or browser Worker `fetch()`).
pub trait Net: Send + Sync {
    fn post<'a>(
        &'a self,
        route: &'a str,
        body: Vec<u8>,
        response_size_limit: Option<usize>,
    ) -> BoxFuture<'a, Result<Vec<u8>, String>>;
}

/// Structured host logging sink (never pass secrets or private keys).
pub trait Log: Send + Sync {
    fn emit(&self, scope: &str, level: LogLevel, message: &str);
}

/// Runtime wallet configuration supplied by the host shell.
pub trait Config: Send + Sync {
    fn daemon_url(&self) -> String;
    fn network(&self) -> NetworkKind;
    fn fast_sync(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkKind {
    Mainnet,
    Stagenet,
    Testnet,
}

/// Default OS/WebCrypto CSPRNG backed by `getrandom`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsHostRng;

impl Rng for OsHostRng {
    fn fill_bytes(&self, dest: &mut [u8]) -> Result<(), String> {
        use rand_core::RngCore;
        rand_core::OsRng
            .try_fill_bytes(dest)
            .map_err(|e| format!("rng failed: {e}"))
    }
}
