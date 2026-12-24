//! A client for rtc-node's WebSocket API, protocol v3 (libp2p-rtc's PROTOCOL.md): what the daemon needs of it, i.e.
//! message channels with credit both ways. Cut down from freeseek's crates/core/src/rtc/client.rs:
//!
//! MIT License, Copyright (c) 2026 Maciej Krüger
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
//! documentation files (the "Software"), to deal in the Software without restriction, including without limitation the
//! rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to
//! permit persons to whom the Software is furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all copies or substantial portions of
//! the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
//! WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
//! COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
//! OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::err;

/// Receive credit goes back once this many messages are done with (at most the node's window, 16).
const CREDIT_BATCH: u32 = 8;
const CLOSED: &str = "connection to rtc-node closed";

struct ChanState {
    credit: Arc<Semaphore>,
    /// Dropped when the channel ends.
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: Option<mpsc::UnboundedReceiver<Vec<u8>>>,
}

impl ChanState {
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        ChanState { credit: Arc::new(Semaphore::new(0)), tx, rx: Some(rx) }
    }
}

#[derive(Default)]
struct Shared {
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    /// Channels by id: created by whichever comes first, an event or the reply naming it.
    channels: HashMap<u32, ChanState>,
    incoming: Option<mpsc::UnboundedSender<Channel>>,
}

struct Inner {
    out: mpsc::UnboundedSender<Message>,
    next_id: AtomicU64,
    shared: Mutex<Shared>,
    peer_id: Mutex<String>,
    hint: Mutex<String>,
    closed: watch::Sender<bool>,
}

/// A session with rtc-node; it ends when the WebSocket closes.
#[derive(Clone)]
pub struct Node(Arc<Inner>);

/// A reliable, ordered message channel to a peer.
pub struct Channel {
    pub peer: String,
    pub sender: Sender,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    /// The last message returned isn't counted as done yet.
    reading: bool,
    done: u32,
}

/// A channel's sending half.
#[derive(Clone)]
pub struct Sender {
    ch: u32,
    node: Node,
    credit: Arc<Semaphore>,
}

impl Node {
    /// Connects to `url` (`ws://…/v3`) with the node's own token.
    pub async fn connect(url: &str, token: &str) -> Result<Node, String> {
        let mut request = url.into_client_request().map_err(err)?;
        request.headers_mut().insert("Sec-WebSocket-Protocol", "libp2p-rtc.v3".parse().expect("a header value"));
        let (ws, _) = tokio_tungstenite::connect_async(request).await.map_err(|e| format!("connecting to rtc-node: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
        tokio::spawn(async move {
            while let Some(m) = out_rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        let node = Node(Arc::new(Inner {
            out,
            next_id: AtomicU64::new(1),
            shared: Mutex::default(),
            peer_id: Mutex::default(),
            hint: Mutex::default(),
            closed: watch::channel(false).0,
        }));
        let reader = node.clone();
        tokio::spawn(async move {
            while let Some(Ok(message)) = stream.next().await {
                match message {
                    Message::Text(text) => reader.on_text(&text),
                    Message::Binary(bytes) => reader.on_binary(&bytes),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            reader.on_closed();
        });
        let hello = node
            .request(
                "hello",
                json!({ "version": 3, "recvCredit": true, "regular": { "tor": false }, "app": "Spore",
                        "scopes": { "protocols": ["/spore/"], "status": false }, "auth": { "token": token } }),
            )
            .await?;
        let regular = &hello["regular"];
        *node.0.peer_id.lock().expect("lock") = regular["peerId"].as_str().ok_or("rtc-node gave this session no identity")?.into();
        *node.0.hint.lock().expect("lock") = regular["hint"].as_str().unwrap_or_default().into();
        Ok(node)
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.0.shared.lock().expect("rtc-node client lock")
    }

    pub fn peer_id(&self) -> String {
        self.0.peer_id.lock().expect("lock").clone()
    }

    /// Our signed addresses (`rtc1.…`); they change.
    pub fn hint(&self) -> String {
        self.0.hint.lock().expect("lock").clone()
    }

    /// Resolves once the session has ended.
    pub async fn closed(&self) {
        let _ = self.0.closed.subscribe().wait_for(|c| *c).await;
    }

    async fn request(&self, op: &str, mut params: Value) -> Result<Value, String> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.shared().pending.insert(id, tx);
        params["id"] = id.into();
        params["op"] = op.into();
        self.0.out.send(Message::Text(params.to_string().into())).map_err(|_| CLOSED)?;
        rx.await.map_err(|_| CLOSED)?
    }

    /// Accepts the channels peers open on `protocol`.
    pub async fn register(&self, protocol: &str) -> Result<mpsc::UnboundedReceiver<Channel>, String> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.shared().incoming = Some(tx);
        self.request("register", json!({ "protocol": protocol })).await?;
        Ok(rx)
    }

    /// Opens a channel to `peer` on `protocol`; `hint` speeds up the first connection.
    pub async fn open(&self, peer: &str, protocol: &str, hint: Option<&str>) -> Result<Channel, String> {
        let ok = self.request("open", json!({ "peer": peer, "protocol": protocol, "hint": hint })).await?;
        let ch = ok["ch"].as_u64().ok_or("rtc-node opened no channel")? as u32;
        self.channel(ch, peer.into()).ok_or_else(|| "rtc-node named a channel twice".into())
    }

    fn channel(&self, ch: u32, peer: String) -> Option<Channel> {
        let mut shared = self.shared();
        let state = shared.channels.entry(ch).or_insert_with(ChanState::new);
        let rx = state.rx.take()?;
        let sender = Sender { ch, node: self.clone(), credit: state.credit.clone() };
        Some(Channel { peer, sender, rx, reading: false, done: 0 })
    }

    fn on_text(&self, text: &str) {
        let Ok(v) = serde_json::from_str::<Value>(text) else { return };
        if let Some(id) = v["id"].as_u64() {
            let result = match v.get("err") {
                Some(e) => Err(format!("rtc-node: {}: {}", e["code"].as_str().unwrap_or("error"), e["message"].as_str().unwrap_or_default())),
                None => Ok(v["ok"].clone()),
            };
            if let Some(tx) = self.shared().pending.remove(&id) {
                let _ = tx.send(result);
            }
            return;
        }
        let ch = v["ch"].as_u64().map(|c| c as u32);
        match (v["ev"].as_str().unwrap_or_default(), ch) {
            ("incoming", Some(ch)) => {
                let channel = self.channel(ch, v["peer"].as_str().unwrap_or_default().into());
                if let (Some(channel), Some(acceptor)) = (channel, &self.shared().incoming) {
                    let _ = acceptor.send(channel);
                }
            }
            ("credit", Some(ch)) => {
                let n = v["messages"].as_u64().unwrap_or(0) as usize;
                self.shared().channels.entry(ch).or_insert_with(ChanState::new).credit.add_permits(n);
            }
            // The peer is done with it: so are we (Spore's channels don't half-close).
            ("eof", Some(ch)) => self.end(ch),
            ("closed", Some(ch)) => self.end(ch),
            ("hint", _) if v["as"].as_str().is_none_or(|a| a == "regular") => {
                *self.0.hint.lock().expect("lock") = v["hint"].as_str().unwrap_or_default().into();
            }
            _ => {}
        }
    }

    fn on_binary(&self, bytes: &[u8]) {
        let Some((head, payload)) = bytes.split_first_chunk::<4>() else { return };
        if let Some(state) = self.shared().channels.get(&u32::from_be_bytes(*head)) {
            let _ = state.tx.send(payload.to_vec());
        }
    }

    fn end(&self, ch: u32) {
        if let Some(state) = self.shared().channels.remove(&ch) {
            state.credit.close();
        }
    }

    fn on_closed(&self) {
        let mut shared = self.shared();
        shared.pending.clear(); // their callers see the session closed
        shared.channels.drain().for_each(|(_, state)| state.credit.close());
        shared.incoming = None;
        drop(shared);
        self.0.closed.send_replace(true);
    }
}

impl Sender {
    /// Sends one message, waiting for credit (the peer reading earlier ones).
    pub async fn send(&self, message: &[u8]) -> Result<(), String> {
        self.credit.acquire().await.map_err(|_| "channel closed")?.forget();
        let frame = [&self.ch.to_be_bytes()[..], message].concat();
        self.node.0.out.send(Message::Binary(frame.into())).map_err(|_| CLOSED.into())
    }

    pub async fn close(&self) {
        self.node.end(self.ch);
        let _ = self.node.request("reset", json!({ "ch": self.ch })).await;
    }
}

impl Channel {
    /// The next message; `None` once the channel ended. Asking for it says the one before is done with: only then does
    /// the peer get to send more, so a slow disk slows the peer instead of filling our memory.
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        if std::mem::take(&mut self.reading) {
            self.done += 1;
            if self.done >= CREDIT_BATCH {
                let (sender, messages) = (self.sender.clone(), std::mem::take(&mut self.done));
                tokio::spawn(async move { sender.node.request("credit", json!({ "ch": sender.ch, "messages": messages })).await });
            }
        }
        let message = self.rx.recv().await;
        self.reading = message.is_some();
        message
    }
}
