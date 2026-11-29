//! `wasm32-unknown-unknown` browser Web Worker binding for `ripley-wallet-core`.
//!
//! Security boundary:
//! - Private spend/view keys, `kAuth`, `cacheKey`, and single-use signing tickets stay
//!   exclusively inside Wasm linear memory — never exposed as JS objects.
//! - Runs in a standard same-origin dedicated Web Worker with ZERO JSPI, ZERO
//!   `SharedArrayBuffer`, and ZERO COEP requirements (works on Tor Browser & iOS Safari).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use js_sys::{ArrayBuffer, Uint8Array};
use monero_daemon_rpc::prelude::InterfaceError;
use monero_daemon_rpc::{HttpTransport, MoneroDaemon};
use serde::{Deserialize, Serialize};
use serde_json::json;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Headers, Request, RequestInit, RequestMode, Response, WorkerGlobalScope};
use zeroize::Zeroizing;

use crate::chains::{
    btc_compressed_pubkey_hex, btc_p2wpkh_address_from_secret, evm_address_from_secret,
    sign_btc_digest_der, sign_btc_legacy_message, sign_evm_digest, sign_evm_message,
    sign_sol_bytes, sign_sol_message_base58, sol_address_from_secret,
};
use crate::crypto::{
    open_cache_blob, open_v2_wrap, random_bytes, seal_cache_blob, seal_v2_wrap,
    seal_v2_wrap_with_key, TicketGate, V2Wrap, AUTH_WINDOW_MS, DEFAULT_KDF_ITER,
};
use crate::host::NetworkKind;
use crate::monero::{CoreSnapshot, MoneroCoreWallet};
use crate::nostr::{pubkey_hex_from_secret, sign_nostr_event};
use crate::rpc::{WalletRpcRequest, WalletRpcResponse};
use crate::seed::{derive_btc_child, derive_nostr_nip06, derive_wallet, mnemonic_to_seed, WalletKind};
use sha2::{Digest as _, Sha256};

const OUTPUT_DISTRIBUTION_ROUTE: &str = "get_output_distribution.bin";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CoreWrapPayload {
    engine: String,
    spend_key_hex: String,
    cache_key_b64: String,
    network: NetworkKind,
}

#[derive(Clone)]
struct WasmFetchTransport {
    base_url: String,
    dist_cache: Rc<RefCell<Option<(Vec<u8>, Vec<u8>)>>>,
}

// Single-threaded wasm32-unknown-unknown target without atomics.
// `WasmFetchTransport::post` delegates the JS Promise onto `spawn_local` and awaits
// a safe `futures::channel::oneshot::Receiver` which is naturally `Send`.
unsafe impl Send for WasmFetchTransport {}
unsafe impl Sync for WasmFetchTransport {}

impl WasmFetchTransport {
    fn new(server_uri: &str) -> Self {
        Self {
            base_url: server_uri.trim_end_matches('/').to_string(),
            dist_cache: Rc::new(RefCell::new(None)),
        }
    }
}

async fn js_fetch_post(
    url: String,
    body: Vec<u8>,
    response_size_limit: Option<usize>,
) -> Result<Vec<u8>, InterfaceError> {
    let global = js_sys::global()
        .dyn_into::<WorkerGlobalScope>()
        .map_err(|_| InterfaceError::InvalidInterface("not in a Web Worker".into()))?;

    let opts = RequestInit::new();
    opts.set_method("POST");
    opts.set_mode(RequestMode::Cors);

    let headers = Headers::new()
        .map_err(|_| InterfaceError::InvalidInterface("headers init failed".into()))?;
    let content_type = if url.ends_with(".bin") {
        "application/octet-stream"
    } else {
        "application/json"
    };
    let _ = headers.set("content-type", content_type);
    opts.set_headers(&headers);

    if !body.is_empty() {
        let u8arr = Uint8Array::from(body.as_slice());
        opts.set_body(&u8arr.into());
    }

    let req = Request::new_with_str_and_init(&url, &opts)
        .map_err(|e| InterfaceError::InvalidInterface(format!("request init failed: {e:?}")))?;
    let resp_val = JsFuture::from(global.fetch_with_request(&req))
        .await
        .map_err(|e| InterfaceError::InvalidInterface(format!("fetch failed: {e:?}")))?;
    let resp: Response = resp_val
        .dyn_into()
        .map_err(|_| InterfaceError::InvalidInterface("bad response object".into()))?;

    let status = resp.status();
    let ab_promise = resp
        .array_buffer()
        .map_err(|_| InterfaceError::InvalidInterface("response arrayBuffer failed".into()))?;
    let ab_val = JsFuture::from(ab_promise)
        .await
        .map_err(|_| InterfaceError::InvalidInterface("response read failed".into()))?;
    let ab: ArrayBuffer = ab_val
        .dyn_into()
        .map_err(|_| InterfaceError::InvalidInterface("bad arrayBuffer".into()))?;
    let bytes = Uint8Array::new(&ab).to_vec();

    if let Some(limit) = response_size_limit {
        if bytes.len() > limit {
            return Err(InterfaceError::InvalidInterface("response exceeded size limit".into()));
        }
    }
    if !(200..300).contains(&status) {
        // Preserve JSON-RPC error envelopes (monero-oxide probes batch support expecting -32700).
        let is_rpc_err = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("error").cloned())
            .is_some();
        if !is_rpc_err {
            return Err(InterfaceError::InvalidInterface(format!("HTTP {status}")));
        }
    }
    Ok(bytes)
}

impl HttpTransport for WasmFetchTransport {
    fn post(
        &self,
        route: &str,
        body: Vec<u8>,
        response_size_limit: Option<usize>,
    ) -> impl core::future::Future<Output = Result<Vec<u8>, InterfaceError>> + Send {
        let is_dist = route == OUTPUT_DISTRIBUTION_ROUTE;
        if is_dist {
            if let Some((cached_req, cached_res)) = self.dist_cache.borrow().as_ref() {
                if cached_req == &body {
                    let hit = cached_res.clone();
                    return futures::future::Either::Left(async move { Ok(hit) });
                }
            }
        }
        let url = format!("{}/{}", self.base_url, route.trim_start_matches('/'));
        let cache_handle = self.dist_cache.clone();
        let req_for_cache = if is_dist { Some(body.clone()) } else { None };
        let (tx, rx) = futures::channel::oneshot::channel();
        spawn_local(async move {
            let res = js_fetch_post(url, body, response_size_limit).await;
            if let (Ok(ref bytes), Some(req_body)) = (&res, req_for_cache) {
                *cache_handle.borrow_mut() = Some((req_body, bytes.clone()));
            }
            let _ = tx.send(res);
        });
        futures::future::Either::Right(async move {
            rx.await
                .unwrap_or_else(|_| Err(InterfaceError::InvalidInterface("fetch task cancelled".into())))
        })
    }
}

struct OpenWalletSession {
    wallet: MoneroCoreWallet,
    server_uri: String,
    daemon: Option<MoneroDaemon<WasmFetchTransport>>,
    kauth: Zeroizing<[u8; 32]>,
    salt: Vec<u8>,
    iter: u32,
    wrap: V2Wrap,
    cache_key: Zeroizing<[u8; 32]>,
    auth_until_ms: u64,
}

impl OpenWalletSession {
    async fn daemon(&mut self) -> Result<MoneroDaemon<WasmFetchTransport>, String> {
        if let Some(d) = self.daemon.as_ref() {
            return Ok(d.clone());
        }
        let transport = WasmFetchTransport::new(&self.server_uri);
        let d = MoneroDaemon::new(transport)
            .await
            .map_err(|e| format!("daemon connect failed: {e:?}"))?;
        self.daemon = Some(d.clone());
        Ok(d)
    }
}

struct RootVaultSession {
    seed: Zeroizing<[u8; 64]>,
}

fn parse_digest32(hex_str: &str) -> Result<[u8; 32], String> {
    let clean = hex_str.trim().strip_prefix("0x").unwrap_or(hex_str.trim());
    let bytes = hex::decode(clean).map_err(|_| "bad digest hex".to_string())?;
    bytes
        .try_into()
        .map_err(|_| "digest must be exactly 32 bytes".to_string())
}

#[derive(Default)]
struct WorkerState {
    sessions: HashMap<String, OpenWalletSession>,
    vaults: HashMap<String, RootVaultSession>,
    tickets: TicketGate,
}

thread_local! {
    static STATE: Rc<RefCell<WorkerState>> = Rc::new(RefCell::new(WorkerState::default()));
}

async fn handle_request(req: WalletRpcRequest) -> Result<serde_json::Value, String> {
    match req {
        WalletRpcRequest::CreateWallet {
            wallet_id,
            passphrase,
            private_spend_key,
            restore_height,
            server_uri,
            network,
        } => {
            let wallet = MoneroCoreWallet::from_spend_hex(&private_spend_key, network, restore_height)?;
            let cache_key = Zeroizing::new(random_bytes::<32>()?);
            let payload = CoreWrapPayload {
                engine: "ripley-wallet-core:v1".into(),
                spend_key_hex: wallet.spend_key_hex().to_string(),
                cache_key_b64: crate::crypto::b64_encode(&*cache_key),
                network,
            };
            let (wrap, kauth) = seal_v2_wrap(&passphrase, &payload)?;
            let salt = crate::crypto::b64_decode(&wrap.salt)?;
            let addr = wallet.primary_address()?;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(
                    wallet_id,
                    OpenWalletSession {
                        wallet,
                        server_uri,
                        daemon: None,
                        kauth,
                        salt,
                        iter: DEFAULT_KDF_ITER,
                        wrap,
                        cache_key,
                        auth_until_ms: 0,
                    },
                );
            });
            Ok(json!({ "address": addr }))
        }
        WalletRpcRequest::OpenWallet {
            wallet_id,
            passphrase,
            wrap,
            cache,
            gen,
            wallet_index,
            server_uri,
        } => {
            let (payload, kauth, salt): (CoreWrapPayload, _, _) = open_v2_wrap(&passphrase, &wrap)?;
            let raw_ck = Zeroizing::new(crate::crypto::b64_decode(&payload.cache_key_b64)?);
            if raw_ck.len() != 32 {
                return Err("ros_bad_wrap".into());
            }
            let mut cache_key = Zeroizing::new([0u8; 32]);
            cache_key.copy_from_slice(&raw_ck);

            let wallet = if let Some(blob) = cache {
                let pt = open_cache_blob(&cache_key, wallet_index, gen, &blob)?;
                let snap: CoreSnapshot =
                    serde_json::from_slice(&pt).map_err(|_| "ros_bad_cache".to_string())?;
                MoneroCoreWallet::from_snapshot(&payload.spend_key_hex, snap)?
            } else {
                MoneroCoreWallet::from_spend_hex(&payload.spend_key_hex, payload.network, 0)?
            };
            let scanned = wallet.scanned_txids();
            let iter = wrap.iter;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(
                    wallet_id,
                    OpenWalletSession {
                        wallet,
                        server_uri,
                        daemon: None,
                        kauth,
                        salt,
                        iter,
                        wrap,
                        cache_key,
                        auth_until_ms: 0,
                    },
                );
            });
            Ok(json!({ "scanned": scanned }))
        }
        WalletRpcRequest::Authorize {
            wallet_id,
            passphrase,
            now_ms,
        } => STATE.with(|s| {
            let mut st = s.borrow_mut();
            let sess = st.sessions.get_mut(&wallet_id).ok_or("ros_not_open")?;
            let (_opened, _, _): (CoreWrapPayload, _, _) = open_v2_wrap(&passphrase, &sess.wrap)?;
            sess.auth_until_ms = now_ms.saturating_add(AUTH_WINDOW_MS);
            Ok(json!({ "authorizedUntil": sess.auth_until_ms }))
        }),
        WalletRpcRequest::IssueTicket {
            wallet_id,
            sign_method,
            args,
            now_ms,
        } => STATE.with(|s| {
            let mut st = s.borrow_mut();
            let auth_until = st
                .sessions
                .get(&wallet_id)
                .ok_or("ros_not_open")?
                .auth_until_ms;
            if now_ms >= auth_until {
                return Err("ros_not_authorized".into());
            }
            let ticket = st.tickets.issue(&wallet_id, &sign_method, &args, now_ms)?;
            Ok(json!({ "ticket": ticket }))
        }),
        WalletRpcRequest::Save {
            wallet_id,
            gen,
            wallet_index,
            scanned,
        } => STATE.with(|s| {
            let mut st = s.borrow_mut();
            let sess = st.sessions.get_mut(&wallet_id).ok_or("ros_not_open")?;
            let snap = sess.wallet.to_snapshot(&scanned);
            let snap_bytes = Zeroizing::new(serde_json::to_vec(&snap).map_err(|e| e.to_string())?);
            let cache = seal_cache_blob(&sess.cache_key, wallet_index, gen, &snap_bytes)?;
            let payload = CoreWrapPayload {
                engine: "ripley-wallet-core:v1".into(),
                spend_key_hex: sess.wallet.spend_key_hex().to_string(),
                cache_key_b64: crate::crypto::b64_encode(&*sess.cache_key),
                network: snap.network,
            };
            let wrap = seal_v2_wrap_with_key(&sess.kauth, &sess.salt, sess.iter, &payload)?;
            sess.wrap = wrap.clone();
            Ok(json!({
                "wrap": wrap,
                "cache": cache,
                "height": sess.wallet.scan_height(),
            }))
        }),
        WalletRpcRequest::SyncBatch {
            wallet_id,
            max_blocks,
            prefer_bulk,
        } => {
            // Take session out across await (single-threaded wasm worker — safe & panic-free).
            let mut sess = STATE.with(|s| s.borrow_mut().sessions.remove(&wallet_id))
                .ok_or("ros_not_open")?;
            let res = async {
                let daemon = sess.daemon().await?;
                sess.wallet.sync_batch(&daemon, max_blocks, prefer_bulk).await
            }
            .await;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(wallet_id, sess);
            });
            let batch = res?;
            Ok(serde_json::to_value(batch).map_err(|e| e.to_string())?)
        }
        WalletRpcRequest::GetHeight { wallet_id } => STATE.with(|s| {
            let st = s.borrow();
            let sess = st.sessions.get(&wallet_id).ok_or("ros_not_open")?;
            Ok(json!(sess.wallet.scan_height()))
        }),
        WalletRpcRequest::GetDaemonHeight { wallet_id } => {
            let mut sess = STATE.with(|s| s.borrow_mut().sessions.remove(&wallet_id))
                .ok_or("ros_not_open")?;
            let res = async {
                use monero_daemon_rpc::prelude::ProvidesBlockchainMeta;
                let daemon = sess.daemon().await?;
                let tip = daemon
                    .latest_block_number()
                    .await
                    .map_err(|e| format!("daemon height failed: {e:?}"))? as u64;
                Ok::<u64, String>(tip.saturating_add(1))
            }
            .await;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(wallet_id, sess);
            });
            Ok(json!(res?))
        }
        WalletRpcRequest::GetBalance {
            wallet_id,
            account_index,
        } => STATE.with(|s| {
            let st = s.borrow();
            let sess = st.sessions.get(&wallet_id).ok_or("ros_not_open")?;
            Ok(serde_json::to_value(sess.wallet.balance(account_index)).map_err(|e| e.to_string())?)
        }),
        WalletRpcRequest::GetAddress {
            wallet_id,
            account_index,
            address_index,
        } => STATE.with(|s| {
            let st = s.borrow();
            let sess = st.sessions.get(&wallet_id).ok_or("ros_not_open")?;
            Ok(json!(sess.wallet.address(account_index, address_index)?))
        }),
        WalletRpcRequest::GetSubaddresses {
            wallet_id,
            account_index,
        } => STATE.with(|s| {
            let st = s.borrow();
            let sess = st.sessions.get(&wallet_id).ok_or("ros_not_open")?;
            Ok(serde_json::to_value(sess.wallet.subaddresses(account_index)?).map_err(|e| e.to_string())?)
        }),
        WalletRpcRequest::CreateSubaddress {
            wallet_id,
            account_index,
            label,
        } => STATE.with(|s| {
            let mut st = s.borrow_mut();
            let sess = st.sessions.get_mut(&wallet_id).ok_or("ros_not_open")?;
            Ok(serde_json::to_value(sess.wallet.create_subaddress(account_index, label)?)
                .map_err(|e| e.to_string())?)
        }),
        WalletRpcRequest::SetSubaddressLabel {
            wallet_id,
            account_index,
            index,
            label,
        } => STATE.with(|s| {
            let mut st = s.borrow_mut();
            let sess = st.sessions.get_mut(&wallet_id).ok_or("ros_not_open")?;
            sess.wallet.set_subaddress_label(account_index, index, label);
            Ok(json!(true))
        }),
        WalletRpcRequest::GetTxs {
            wallet_id,
            account_index,
        } => STATE.with(|s| {
            let st = s.borrow();
            let sess = st.sessions.get(&wallet_id).ok_or("ros_not_open")?;
            Ok(serde_json::to_value(sess.wallet.txs(account_index)).map_err(|e| e.to_string())?)
        }),
        WalletRpcRequest::GetOutputs {
            wallet_id,
            account_index,
        } => STATE.with(|s| {
            let st = s.borrow();
            let sess = st.sessions.get(&wallet_id).ok_or("ros_not_open")?;
            Ok(serde_json::to_value(sess.wallet.outputs(account_index)).map_err(|e| e.to_string())?)
        }),
        WalletRpcRequest::FreezeOutput {
            wallet_id,
            key_image,
        } => STATE.with(|s| {
            let mut st = s.borrow_mut();
            let sess = st.sessions.get_mut(&wallet_id).ok_or("ros_not_open")?;
            sess.wallet.freeze_output(&key_image);
            Ok(json!(true))
        }),
        WalletRpcRequest::ThawOutput {
            wallet_id,
            key_image,
        } => STATE.with(|s| {
            let mut st = s.borrow_mut();
            let sess = st.sessions.get_mut(&wallet_id).ok_or("ros_not_open")?;
            sess.wallet.thaw_output(&key_image);
            Ok(json!(true))
        }),
        WalletRpcRequest::GetTxKey { wallet_id, hash } => STATE.with(|s| {
            let st = s.borrow();
            let sess = st.sessions.get(&wallet_id).ok_or("ros_not_open")?;
            Ok(json!(sess.wallet.tx_key(&hash)))
        }),
        WalletRpcRequest::KeyImageStatuses {
            wallet_id,
            key_images,
        } => {
            let mut sess = STATE.with(|s| s.borrow_mut().sessions.remove(&wallet_id))
                .ok_or("ros_not_open")?;
            let res = async {
                let daemon = sess.daemon().await?;
                sess.wallet.key_image_statuses(&daemon, &key_images).await
            }
            .await;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(wallet_id, sess);
            });
            Ok(json!(res?))
        }
        WalletRpcRequest::CreateTx {
            wallet_id,
            ticket,
            args,
            now_ms,
        } => {
            STATE.with(|s| {
                s.borrow_mut()
                    .tickets
                    .consume(&ticket, &wallet_id, "createTx", &args, now_ms)
            })?;
            let account = args.get("accountIndex").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let dest = args
                .get("address")
                .and_then(|v| v.as_str())
                .ok_or("missing destination address")?
                .to_string();
            let amount: u64 = args
                .get("amount")
                .and_then(|v| v.as_str())
                .ok_or("missing amount")?
                .parse()
                .map_err(|_| "bad amount")?;
            let priority = args.get("priority").and_then(|v| v.as_u64()).unwrap_or(2) as u8;
            let mut sess = STATE.with(|s| s.borrow_mut().sessions.remove(&wallet_id))
                .ok_or("ros_not_open")?;
            let res = async {
                let daemon = sess.daemon().await?;
                sess.wallet
                    .create_or_sweep_tx(&daemon, account, &dest, Some(amount), priority)
                    .await
            }
            .await;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(wallet_id, sess);
            });
            Ok(serde_json::to_value(res?).map_err(|e| e.to_string())?)
        }
        WalletRpcRequest::Sweep {
            wallet_id,
            ticket,
            args,
            now_ms,
        } => {
            STATE.with(|s| {
                s.borrow_mut()
                    .tickets
                    .consume(&ticket, &wallet_id, "sweep", &args, now_ms)
            })?;
            let account = args.get("accountIndex").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let dest = args
                .get("address")
                .and_then(|v| v.as_str())
                .ok_or("missing destination address")?
                .to_string();
            let priority = args.get("priority").and_then(|v| v.as_u64()).unwrap_or(2) as u8;
            let mut sess = STATE.with(|s| s.borrow_mut().sessions.remove(&wallet_id))
                .ok_or("ros_not_open")?;
            let res = async {
                let daemon = sess.daemon().await?;
                sess.wallet
                    .create_or_sweep_tx(&daemon, account, &dest, None, priority)
                    .await
            }
            .await;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(wallet_id, sess);
            });
            Ok(serde_json::to_value(res?).map_err(|e| e.to_string())?)
        }
        WalletRpcRequest::Relay {
            wallet_id,
            ticket,
            args,
            now_ms,
        } => {
            STATE.with(|s| {
                s.borrow_mut()
                    .tickets
                    .consume(&ticket, &wallet_id, "relay", &args, now_ms)
            })?;
            let metadata_list: Vec<String> = args
                .get("metadata")
                .and_then(|v| v.as_array())
                .ok_or("missing metadata array")?
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            let mut sess = STATE.with(|s| s.borrow_mut().sessions.remove(&wallet_id))
                .ok_or("ros_not_open")?;
            let res = async {
                let daemon = sess.daemon().await?;
                let mut hashes = Vec::with_capacity(metadata_list.len());
                for meta in &metadata_list {
                    let h = sess.wallet.relay_tx(&daemon, meta, now_ms / 1000).await?;
                    hashes.push(h);
                }
                Ok::<Vec<String>, String>(hashes)
            }
            .await;
            STATE.with(|s| {
                s.borrow_mut().sessions.insert(wallet_id, sess);
            });
            Ok(json!(res?))
        }
        WalletRpcRequest::CloseWallet { wallet_id } => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.sessions.remove(&wallet_id);
                st.tickets.revoke_wallet(&wallet_id);
            });
            Ok(json!(true))
        }
        WalletRpcRequest::OpenRootVault {
            vault_id,
            mnemonic,
            passphrase,
        } => {
            let seed = mnemonic_to_seed(&mnemonic, &passphrase)?;
            let fp = hex::encode(&Sha256::digest(&*seed)[..8]);
            STATE.with(|s| {
                s.borrow_mut()
                    .vaults
                    .insert(vault_id, RootVaultSession { seed });
            });
            Ok(json!({ "fingerprint": fp }))
        }
        WalletRpcRequest::CloseRootVault { vault_id } => {
            STATE.with(|s| {
                s.borrow_mut().vaults.remove(&vault_id);
            });
            Ok(json!(true))
        }
        WalletRpcRequest::VaultDeriveEvmAddress { vault_id, index } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let derived = derive_wallet(&*v.seed, WalletKind::Evm, index)?;
            let address = evm_address_from_secret(&derived.key)?;
            Ok(json!({ "address": address, "path": derived.path }))
        }),
        WalletRpcRequest::VaultDeriveSolAddress { vault_id, index } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let derived = derive_wallet(&*v.seed, WalletKind::Solana, index)?;
            let address = sol_address_from_secret(&derived.key);
            Ok(json!({ "address": address, "path": derived.path }))
        }),
        WalletRpcRequest::VaultDeriveBtcAddress {
            vault_id,
            account,
            chain,
            index,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let key = derive_btc_child(&*v.seed, account, chain, index)?;
            let address = btc_p2wpkh_address_from_secret(&key)?;
            let pubkey_hex = btc_compressed_pubkey_hex(&key)?;
            let path = format!("m/84'/0'/{account}'/{chain}/{index}");
            Ok(json!({ "address": address, "pubkeyHex": pubkey_hex, "path": path }))
        }),
        WalletRpcRequest::VaultDeriveNostrPubkey { vault_id, account } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let key = derive_nostr_nip06(&*v.seed, account)?;
            let pubkey = pubkey_hex_from_secret(&key)?;
            let path = format!("m/44'/1237'/{account}'/0/0");
            Ok(json!({ "pubkey": pubkey, "path": path }))
        }),
        WalletRpcRequest::VaultSignEvmMessage {
            vault_id,
            index,
            message,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let derived = derive_wallet(&*v.seed, WalletKind::Evm, index)?;
            let address = evm_address_from_secret(&derived.key)?;
            let signature = sign_evm_message(&derived.key, &message)?;
            Ok(json!({ "address": address, "signature": signature }))
        }),
        WalletRpcRequest::VaultSignEvmDigest {
            vault_id,
            index,
            digest_hex,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let digest = parse_digest32(&digest_hex)?;
            let derived = derive_wallet(&*v.seed, WalletKind::Evm, index)?;
            let address = evm_address_from_secret(&derived.key)?;
            let signature = sign_evm_digest(&derived.key, &digest)?;
            Ok(json!({ "address": address, "signature": signature }))
        }),
        WalletRpcRequest::VaultSignBtcLegacyMessage {
            vault_id,
            account,
            chain,
            index,
            message,
            kind,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let key = derive_btc_child(&*v.seed, account, chain, index)?;
            let address = btc_p2wpkh_address_from_secret(&key)?;
            let signature = sign_btc_legacy_message(&key, &message, kind)?;
            Ok(json!({ "address": address, "signature": signature }))
        }),
        WalletRpcRequest::VaultSignBtcDigestDer {
            vault_id,
            account,
            chain,
            index,
            digest_hex,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let digest = parse_digest32(&digest_hex)?;
            let key = derive_btc_child(&*v.seed, account, chain, index)?;
            let address = btc_p2wpkh_address_from_secret(&key)?;
            let pubkey_hex = btc_compressed_pubkey_hex(&key)?;
            let signature_der_hex = sign_btc_digest_der(&key, &digest)?;
            Ok(json!({
                "address": address,
                "pubkeyHex": pubkey_hex,
                "signatureDerHex": signature_der_hex,
            }))
        }),
        WalletRpcRequest::VaultSignSolMessage {
            vault_id,
            index,
            message,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let derived = derive_wallet(&*v.seed, WalletKind::Solana, index)?;
            let address = sol_address_from_secret(&derived.key);
            let signature = sign_sol_message_base58(&derived.key, &message);
            Ok(json!({ "address": address, "signature": signature }))
        }),
        WalletRpcRequest::VaultSignSolBytes {
            vault_id,
            index,
            payload_b64,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let payload = crate::crypto::b64_decode(&payload_b64)?;
            let derived = derive_wallet(&*v.seed, WalletKind::Solana, index)?;
            let address = sol_address_from_secret(&derived.key);
            let sig = sign_sol_bytes(&derived.key, &payload);
            let sig_b64 = crate::crypto::b64_encode(&sig);
            let sig_b58 = bs58::encode(sig).into_string();
            Ok(json!({
                "address": address,
                "signatureB64": sig_b64,
                "signatureB58": sig_b58,
            }))
        }),
        WalletRpcRequest::VaultSignNostrEvent {
            vault_id,
            account,
            event,
        } => STATE.with(|s| {
            let st = s.borrow();
            let v = st.vaults.get(&vault_id).ok_or("ros_vault_not_open")?;
            let key = derive_nostr_nip06(&*v.seed, account)?;
            let signed = sign_nostr_event(&key, &event)?;
            Ok(serde_json::to_value(signed).map_err(|e| e.to_string())?)
        }),
    }
}

/// Primary JSON-RPC entrypoint invoked by the same-origin browser Web Worker.
#[wasm_bindgen]
pub async fn wallet_rpc(request_json: String) -> String {
    let resp = match serde_json::from_str::<WalletRpcRequest>(&request_json) {
        Ok(req) => match handle_request(req).await {
            Ok(val) => WalletRpcResponse::ok(val),
            Err(err) => WalletRpcResponse::err(err),
        },
        Err(e) => WalletRpcResponse::err(format!("bad rpc request: {e}")),
    };
    serde_json::to_string(&resp)
        .unwrap_or_else(|_| r#"{"ok":false,"error":"response serialize failed"}"#.to_string())
}

/// Return the core engine version banner for diagnostics & feature probing.
#[wasm_bindgen]
pub fn wallet_core_version() -> String {
    format!("ripley-wallet-core/{}", env!("CARGO_PKG_VERSION"))
}
