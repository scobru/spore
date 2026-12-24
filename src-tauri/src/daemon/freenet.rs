//! A Freenet node's client for the P2P contract: reads and updates the directory and our catalog, and follows the
//! contract's signed pointer (the Rust side of src/lib/freenetP2p.ts and src/lib/contractPointer.ts).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use freenet_stdlib::client_api::{ClientRequest, ContractRequest, ContractResponse, ErrorKind, HostResponse, WebApi};
use freenet_stdlib::prelude::*;
use serde::{Deserialize, Serialize};

use super::{err, log};

const WASM: &[u8] = include_bytes!("../../../src/wasm/p2p_contract.wasm");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);

/// contractPointer.ts has the same four values and says what they are; a test keeps them equal.
const AUTHOR_KEY: &str = "80d32708019c450971a4ee3c165a992cb6461df1fdf76a08b59adc91a72bae42";
const APP_ID: &str = "spore.p2p-contract";
const POINTER_CODE_HASH: &str = "760a3ca41c6309112f1ddbff032fde9b6429c8fb0ad6f5a2bcb7184508ee300b";
const BUNDLED_POINTER_VERSION: u32 = 1;
const RESOLVE_EVERY: Duration = Duration::from_secs(10 * 60);

fn from_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect();
    bytes?.try_into().ok()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn instance(code_hash: &[u8; 32], params: &[u8]) -> ContractInstanceId {
    ContractInstanceId::new(*blake3::Hasher::new().update(code_hash).update(params).finalize().as_bytes())
}

/// The newest build of the contract we trust: never older than the one bundled here.
#[derive(Serialize, Deserialize, Clone)]
struct Floor {
    version: u32,
    code_hash: String,
}

/// Which build of the P2P contract the network uses.
pub struct Code {
    file: PathBuf,
    floor: Mutex<Floor>,
    resolved: Mutex<Option<Instant>>,
}

impl Code {
    pub fn load(file: PathBuf) -> Arc<Code> {
        let bundled = Floor { version: BUNDLED_POINTER_VERSION, code_hash: to_hex(blake3::hash(WASM).as_bytes()) };
        let stored = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice::<Floor>(&b).ok());
        let floor = stored.filter(|f| f.version > bundled.version && from_hex(&f.code_hash).is_some()).unwrap_or(bundled);
        Arc::new(Code { file, floor: Mutex::new(floor), resolved: Mutex::new(None) })
    }

    fn hash(&self) -> [u8; 32] {
        from_hex(&self.floor.lock().expect("floor lock").code_hash).expect("checked when stored")
    }
}

/// A connection to the node, made on first use and again after it drops. One request at a time.
pub struct Freenet {
    url: String,
    code: Arc<Code>,
    api: tokio::sync::Mutex<Option<WebApi>>,
}

enum Reply {
    State(Vec<u8>),
    Done,
    Missing,
}

impl Freenet {
    pub fn new(url: &str, code: Arc<Code>) -> Freenet {
        let sep = if url.contains('?') { '&' } else { '?' };
        Freenet { url: format!("{url}{sep}encodingProtocol=native"), code, api: Default::default() }
    }

    /// Sends a request about contract `id` and waits for its answer. Answers to earlier requests that timed out are
    /// skipped; the node reporting an error counts as `Err`, and a lost connection is opened again next time.
    async fn request(&self, id: ContractInstanceId, request: ContractRequest<'static>) -> Result<Reply, String> {
        let mut slot = self.api.lock().await;
        if slot.is_none() {
            let (stream, _) = tokio::time::timeout(REQUEST_TIMEOUT, tokio_tungstenite::connect_async(&self.url))
                .await
                .map_err(|_| "the Freenet node didn't answer".to_string())?
                .map_err(|e| format!("can't reach the Freenet node: {e}"))?;
            *slot = Some(WebApi::start(stream));
        }
        let api = slot.as_mut().expect("just connected");
        let get = matches!(request, ContractRequest::Get { .. });
        if let Err(e) = api.send(ClientRequest::ContractOp(request)).await {
            *slot = None;
            return Err(format!("lost the Freenet node: {e}"));
        }
        let answer = async {
            loop {
                match api.recv().await {
                    Ok(HostResponse::ContractResponse(r)) => match r {
                        ContractResponse::GetResponse { key, state, .. } if get && *key.id() == id => return Ok(Reply::State(state.as_ref().to_vec())),
                        ContractResponse::PutResponse { key } | ContractResponse::UpdateResponse { key, .. } if !get && *key.id() == id => return Ok(Reply::Done),
                        ContractResponse::NotFound { instance_id } if instance_id == id => return Ok(Reply::Missing),
                        _ => {}
                    },
                    Ok(_) => {}
                    Err(e) => {
                        let lost = matches!(
                            e.kind(),
                            ErrorKind::ChannelClosed | ErrorKind::Disconnect | ErrorKind::TransportProtocolDisconnect | ErrorKind::NodeUnavailable | ErrorKind::Shutdown
                        );
                        return Err((lost, format!("Freenet: {e}")));
                    }
                }
            }
        };
        match tokio::time::timeout(REQUEST_TIMEOUT, answer).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err((lost, e))) => {
                if lost {
                    *slot = None;
                }
                Err(e)
            }
            Err(_) => Err("the Freenet node didn't answer in time".into()),
        }
    }

    /// Whether a connection is open (as of the last request).
    pub async fn connected(&self) -> bool {
        self.api.lock().await.is_some()
    }

    async fn get(&self, id: ContractInstanceId, subscribe: bool) -> Result<Option<Vec<u8>>, String> {
        let request = ContractRequest::Get { key: id, return_contract_code: false, subscribe, blocking_subscribe: false };
        match self.request(id, request).await {
            Ok(Reply::State(state)) if !state.is_empty() => Ok(Some(state)),
            Ok(_) => Ok(None),
            // A node that doesn't have the contract may say so with an error: only a lost connection is one here.
            Err(_) if self.connected().await => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The state of the P2P contract with parameters `room`, if the network has it.
    pub async fn state(&self, room: &str, subscribe: bool) -> Result<Option<Vec<u8>>, String> {
        self.get(instance(&self.code.hash(), room.as_bytes()), subscribe).await
    }

    /// Merges `state` (JSON) into the P2P contract with parameters `room`, creating it if nobody has.
    pub async fn put_or_update(&self, room: &str, state: &serde_json::Value) -> Result<(), String> {
        let bytes = serde_json::to_vec(state).map_err(err)?;
        let hash = self.code.hash();
        let params = Parameters::from(room.as_bytes().to_vec());
        let id = instance(&hash, room.as_bytes());
        let request = if self.get(id, false).await?.is_some() {
            let key = ContractKey::from_params(CodeHash::from(&hash).encode(), params).map_err(err)?;
            ContractRequest::Update { key, data: UpdateData::Delta(StateDelta::from(bytes)) }
        } else {
            if hash != *blake3::hash(WASM).as_bytes() {
                return Err("the network has moved to a newer version of Spore's P2P contract: update Spore".into());
            }
            let code = Arc::new(ContractCode::from(WASM.to_vec()));
            ContractRequest::Put {
                contract: ContractContainer::Wasm(ContractWasmAPIVersion::V1(WrappedContract::new(code, params))),
                state: WrappedState::new(bytes),
                related_contracts: RelatedContracts::new(),
                subscribe: false,
                blocking_subscribe: false,
            }
        };
        self.request(id, request).await.map(drop)
    }

    /// Reads the contract's signed pointer, at most every few minutes. Unpublished, unreachable or unsigned, the
    /// build we already trust stays; an error means its author withdrew the contract.
    pub async fn resolve_pointer(&self) -> Result<(), String> {
        if self.code.resolved.lock().expect("resolved lock").is_some_and(|at| at.elapsed() < RESOLVE_EVERY) {
            return Ok(());
        }
        let params = [&from_hex(AUTHOR_KEY).expect("a key")[..], APP_ID.as_bytes()].concat();
        let id = instance(&from_hex(POINTER_CODE_HASH).expect("a hash"), &params);
        let Some(state) = self.get(id, false).await? else { return Ok(()) };
        let record = match crate::contract_pointer::verify(&params, &state) {
            Ok(record) => record,
            Err(e) => {
                log!("ignoring the contract pointer: {e}");
                return Ok(());
            }
        };
        let mut floor = self.code.floor.lock().expect("floor lock");
        if record.withdrawn && record.version >= floor.version {
            return Err("Spore's P2P contract was withdrawn by its author".into());
        }
        if !record.withdrawn && record.version > floor.version {
            *floor = Floor { version: record.version, code_hash: to_hex(&record.code_hash) };
            super::write_atomically(&self.code.file, &serde_json::to_vec(&*floor).map_err(err)?)?;
        }
        *self.code.resolved.lock().expect("resolved lock") = Some(Instant::now());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_is_the_apps() {
        let ts = include_str!("../../../src/lib/contractPointer.ts");
        for value in [AUTHOR_KEY, APP_ID, POINTER_CODE_HASH] {
            assert!(ts.contains(&format!("\"{value}\"")), "contractPointer.ts has another value for {value}");
        }
        assert!(ts.contains(&format!("BUNDLED_POINTER_VERSION = {BUNDLED_POINTER_VERSION};")));
    }

    #[test]
    fn our_key_is_the_stdlibs() {
        let hash = blake3::hash(WASM);
        let ours = instance(hash.as_bytes(), b"room");
        let params = Parameters::from(b"room".to_vec());
        assert_eq!(*ContractKey::from_params_and_code(&params, ContractCode::from(WASM.to_vec())).id(), ours);
        assert_eq!(*ContractKey::from_params(CodeHash::from(hash.as_bytes()).encode(), params).unwrap().id(), ours);
    }
}
