//! Unified pure-Rust multi-chain wallet core for Ripley Terminal (Desktop & Android)
//! and RipleyOS (same-origin `wasm32` Web Worker).

pub mod crypto;
pub mod host;
pub mod rpc;

#[cfg(feature = "seed")]
pub mod seed;

#[cfg(feature = "chains")]
pub mod chains;

#[cfg(feature = "nostr")]
pub mod nostr;

#[cfg(feature = "monero")]
pub mod monero;

#[cfg(all(feature = "wasm", target_arch = "wasm32"))]
pub mod wasm;
