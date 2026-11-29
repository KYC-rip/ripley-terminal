//! Typed `wallet-rpc` request/response schema shared across Native Tauri IPC
//! and the browser `wasm32` Web Worker `postMessage` boundary.

use serde::{Deserialize, Serialize};

use crate::chains::BtcLegacyKind;
use crate::crypto::{CipherBlob, V2Wrap};
use crate::host::NetworkKind;
use crate::nostr::UnsignedNostrEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "camelCase")]
pub enum WalletRpcRequest {
    CreateWallet {
        wallet_id: String,
        passphrase: String,
        private_spend_key: String,
        restore_height: u64,
        server_uri: String,
        #[serde(default = "default_mainnet")]
        network: NetworkKind,
    },
    OpenWallet {
        wallet_id: String,
        passphrase: String,
        wrap: V2Wrap,
        cache: Option<CipherBlob>,
        gen: u64,
        wallet_index: u32,
        server_uri: String,
    },
    Authorize {
        wallet_id: String,
        passphrase: String,
        now_ms: u64,
    },
    IssueTicket {
        wallet_id: String,
        sign_method: String,
        args: serde_json::Value,
        now_ms: u64,
    },
    Save {
        wallet_id: String,
        gen: u64,
        wallet_index: u32,
        scanned: Vec<String>,
    },
    SyncBatch {
        wallet_id: String,
        max_blocks: u64,
        #[serde(default = "default_true")]
        prefer_bulk: bool,
    },
    GetHeight {
        wallet_id: String,
    },
    GetDaemonHeight {
        wallet_id: String,
    },
    GetBalance {
        wallet_id: String,
        #[serde(default)]
        account_index: u32,
    },
    GetAddress {
        wallet_id: String,
        #[serde(default)]
        account_index: u32,
        #[serde(default)]
        address_index: u32,
    },
    GetSubaddresses {
        wallet_id: String,
        #[serde(default)]
        account_index: u32,
    },
    CreateSubaddress {
        wallet_id: String,
        #[serde(default)]
        account_index: u32,
        label: Option<String>,
    },
    SetSubaddressLabel {
        wallet_id: String,
        #[serde(default)]
        account_index: u32,
        index: u32,
        label: String,
    },
    GetTxs {
        wallet_id: String,
        #[serde(default)]
        account_index: u32,
    },
    GetOutputs {
        wallet_id: String,
        #[serde(default)]
        account_index: u32,
    },
    FreezeOutput {
        wallet_id: String,
        key_image: String,
    },
    ThawOutput {
        wallet_id: String,
        key_image: String,
    },
    GetTxKey {
        wallet_id: String,
        hash: String,
    },
    KeyImageStatuses {
        wallet_id: String,
        key_images: Vec<String>,
    },
    CreateTx {
        wallet_id: String,
        ticket: String,
        args: serde_json::Value,
        now_ms: u64,
    },
    Sweep {
        wallet_id: String,
        ticket: String,
        args: serde_json::Value,
        now_ms: u64,
    },
    Relay {
        wallet_id: String,
        ticket: String,
        args: serde_json::Value,
        now_ms: u64,
    },
    CloseWallet {
        wallet_id: String,
    },

    // ── Multi-chain Root Vault (all private keys stay in Wasm linear memory) ──
    OpenRootVault {
        vault_id: String,
        mnemonic: String,
        #[serde(default)]
        passphrase: String,
    },
    CloseRootVault {
        vault_id: String,
    },
    VaultDeriveEvmAddress {
        vault_id: String,
        #[serde(default)]
        index: u32,
    },
    VaultDeriveSolAddress {
        vault_id: String,
        #[serde(default)]
        index: u32,
    },
    VaultDeriveBtcAddress {
        vault_id: String,
        #[serde(default)]
        account: u32,
        #[serde(default)]
        chain: u32,
        #[serde(default)]
        index: u32,
    },
    VaultDeriveNostrPubkey {
        vault_id: String,
        #[serde(default)]
        account: u32,
    },
    VaultSignEvmMessage {
        vault_id: String,
        #[serde(default)]
        index: u32,
        message: String,
    },
    VaultSignEvmDigest {
        vault_id: String,
        #[serde(default)]
        index: u32,
        digest_hex: String,
    },
    VaultSignBtcLegacyMessage {
        vault_id: String,
        #[serde(default)]
        account: u32,
        #[serde(default)]
        chain: u32,
        #[serde(default)]
        index: u32,
        message: String,
        #[serde(default = "default_btc_p2wpkh")]
        kind: BtcLegacyKind,
    },
    VaultSignBtcDigestDer {
        vault_id: String,
        #[serde(default)]
        account: u32,
        #[serde(default)]
        chain: u32,
        #[serde(default)]
        index: u32,
        digest_hex: String,
    },
    VaultSignSolMessage {
        vault_id: String,
        #[serde(default)]
        index: u32,
        message: String,
    },
    VaultSignSolBytes {
        vault_id: String,
        #[serde(default)]
        index: u32,
        payload_b64: String,
    },
    VaultSignNostrEvent {
        vault_id: String,
        #[serde(default)]
        account: u32,
        event: UnsignedNostrEvent,
    },
}

fn default_btc_p2wpkh() -> BtcLegacyKind {
    BtcLegacyKind::P2wpkh
}

fn default_mainnet() -> NetworkKind {
    NetworkKind::Mainnet
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalletRpcResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl WalletRpcResponse {
    pub fn ok(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(msg.into()),
        }
    }
}
