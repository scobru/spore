//! The daemon as a peer: its directory entry, connections from and to other peers, uploads and downloads. The same
//! protocol as src/lib/freenetP2p.ts, which explains it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::ipc::{Channel, InvokeResponseBody};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};

use super::freenet::Freenet;
use super::{Config, Daemon, Scanned, err, log, node, now_ms};
use crate::rtc::{self, RtcState};
use crate::rtc_node::{self, RtcNodeState};
use crate::scanner::TrackMetadata;
use crate::transfers;

const DIRECTORY_ROOM: &str = "spore-p2p-directory-v1";
const P2P_PROTOCOL: &str = "/spore/p2p/1";
const LIBP2P_LABEL: &str = "spore-p2p:";
const STUN: &str = "stun:stun.l.google.com:19302";
const POLL: Duration = Duration::from_secs(3);
const PRESENCE: Duration = Duration::from_secs(2 * 60);
const RECONNECT: Duration = Duration::from_secs(10);
/// How long a peer has to answer our offer, and an answered offer has to become a connection.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(25);
/// A download that gets nothing for this long is taken as lost, and retried.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK_SIZE: usize = 32 * 1024;
const MAX_RETRIES: u32 = 3;
/// Dated further ahead than this, an entry is dropped (src/lib/clockSkew.ts). Offers older than this went unanswered
/// for so long that nobody waits for them.
const MAX_CLOCK_SKEW_MS: u64 = 5 * 60_000;
/// The contract's limits: a bigger library is published as several catalogs, pages of this many tracks.
const PAGE_TRACKS: usize = 2000;
const MAX_PAGES: usize = 50;
/// Downloads at once from one peer; more wait.
const DOWNLOADS_PER_PEER: usize = 3;
const MAX_ADDRS: usize = 16;
const MAX_ADDR_LEN: usize = 512;
/// Chunk frames start with the transfer id (null-padded) and the offset (f64, little-endian).
const ID_BYTES: usize = 64;
const HEADER_BYTES: usize = ID_BYTES + 8;
/// Both sides show this one (src/lib/freenetP2p.ts has the same).
const FILE_CHANGED: &str = "The file changed since it was shared: its owner has to scan the folder and publish the catalog again";
/// Finished transfers kept for the web UI.
const MAX_FINISHED: usize = 200;

#[derive(Deserialize, Clone)]
struct Libp2pInfo {
    libp2p_id: String,
    #[serde(default)]
    addrs: Vec<String>,
}

impl Libp2pInfo {
    fn hint(&self) -> Option<String> {
        Some(self.addrs.concat()).filter(|h| h.starts_with("rtc1."))
    }
}

#[derive(Deserialize, Clone)]
struct PeerInfo {
    ts: u64,
    libp2p: Option<Libp2pInfo>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Signal {
    signal_id: String,
    from_peer: String,
    to_peer: String,
    created_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    offer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    ts: u64,
}

#[derive(Deserialize, Default)]
struct Directory {
    #[serde(default)]
    peers: HashMap<String, PeerInfo>,
    #[serde(default)]
    signals: HashMap<String, Signal>,
}

impl Directory {
    fn parse(state: &[u8]) -> Result<Directory, String> {
        let mut directory: Directory = serde_json::from_slice(state).map_err(|e| format!("a directory that doesn't parse: {e}"))?;
        let latest = now_ms() + MAX_CLOCK_SKEW_MS;
        directory.peers.retain(|_, p| p.ts <= latest);
        directory.signals.retain(|_, s| s.ts <= latest && s.created_at <= latest);
        Ok(directory)
    }
}

/// A download or upload as the web UI lists it (`TransferItem` in src/types.ts).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    id: String,
    track: TrackMetadata,
    peer_user: String,
    peer_id: String,
    r#type: &'static str,
    status: &'static str,
    progress_percent: f64,
    speed_bps: f64,
    transferred_bytes: u64,
    eta_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip)]
    tick: Option<(Instant, u64)>,
}

impl Transfer {
    fn new(kind: &'static str, id: &str, track: TrackMetadata, peer_user: &str, peer_id: &str, from: u64) -> Transfer {
        Transfer {
            id: id.into(),
            track,
            peer_user: peer_user.into(),
            peer_id: peer_id.into(),
            r#type: kind,
            status: "transferring",
            progress_percent: 0.0,
            speed_bps: 0.0,
            transferred_bytes: from,
            eta_secs: 0,
            local_path: None,
            error: None,
            tick: None,
        }
    }

    fn finished(&self) -> bool {
        matches!(self.status, "completed" | "failed")
    }

    /// Whether the progress is worth showing: a few times a second, not for every chunk.
    fn progress(&mut self, bytes: u64) -> bool {
        self.transferred_bytes = bytes;
        let (at, before) = *self.tick.get_or_insert((Instant::now(), bytes));
        if at.elapsed() < Duration::from_millis(350) && bytes < self.track.size_bytes {
            return false;
        }
        self.speed_bps = bytes.saturating_sub(before) as f64 / at.elapsed().as_secs_f64().max(0.05);
        let left = self.track.size_bytes.saturating_sub(bytes) as f64;
        self.eta_secs = if self.speed_bps > 0.0 { (left / self.speed_bps).ceil() as u64 } else { 0 };
        self.progress_percent = (bytes as f64 / self.track.size_bytes.max(1) as f64 * 100.0).min(100.0);
        self.status = "transferring";
        self.error = None;
        self.tick = Some((Instant::now(), bytes));
        true
    }
}

/// A way to send to a peer. What it sends comes in through [`Daemon::serve`].
#[derive(Clone)]
enum Link {
    Webrtc { peer: u32, channel: u16 },
    Libp2p(node::Sender),
}

/// Messages from a peer; over libp2p the next one only comes once the last was dealt with.
enum Source {
    Webrtc(mpsc::UnboundedReceiver<(bool, Vec<u8>)>),
    Libp2p(node::Channel),
}

impl Source {
    /// The next message, and whether it's text.
    async fn next(&mut self) -> Option<(bool, Vec<u8>)> {
        match self {
            Source::Webrtc(rx) => rx.recv().await,
            Source::Libp2p(channel) => {
                let mut message = channel.recv().await?;
                if message.is_empty() {
                    return Some((false, message));
                }
                let kind = message.remove(0); // a type byte: 1 text, 0 binary
                Some((kind == 1, message))
            }
        }
    }
}

struct Failure {
    error: String,
    /// Trying again can't help.
    fatal: bool,
    /// What we have can't be trusted.
    restart: bool,
}

impl From<String> for Failure {
    fn from(error: String) -> Failure {
        Failure { error, fatal: false, restart: false }
    }
}

enum Event {
    Progress,
    Done(Result<String, Failure>),
}

struct Download {
    peer: String,
    track: TrackMetadata,
    received: AtomicU64,
    cancelled: AtomicBool,
    /// This attempt failed: what still comes from it is ignored.
    failed: AtomicBool,
    events: mpsc::UnboundedSender<Event>,
}

/// An upload being sent, or waiting for the peer's result.
struct Upload {
    peer: String,
    /// The channel it goes over, as numbered in `links`.
    link: u64,
    /// How it ended: saved by the peer, or why not. Dropped when a new request for the same transfer replaces it.
    ended: oneshot::Sender<Result<(), String>>,
}

pub struct P2p {
    /// The directory's own connection.
    freenet: Freenet,
    rtc: RtcState,
    node_process: RtcNodeState,
    node: Mutex<Option<node::Node>>,
    peers: Mutex<HashMap<String, PeerInfo>>,
    /// Open channels by Spore peer id, with a number to tell a newer one from the one it replaced.
    links: Mutex<HashMap<String, (u64, Link)>>,
    next_link: AtomicU64,
    /// One connection attempt per peer at a time: a whole album is queued at once.
    connecting: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// By peer, [`DOWNLOADS_PER_PEER`] each.
    slots: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// Our offers waiting for an answer.
    offers: Mutex<HashMap<String, oneshot::Sender<String>>>,
    downloads: Mutex<HashMap<String, Arc<Download>>>,
    uploads: Mutex<HashMap<String, Upload>>,
    transfers: Mutex<Vec<Transfer>>,
    /// Bumped with every change to `transfers`.
    pub changed: watch::Sender<u64>,
    /// Our directory entry changed: publish it.
    pub announce: Notify,
}

fn encode_description(desc: &impl Serialize) -> Result<String, String> {
    Ok(base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(desc).map_err(err)?))
}

fn decode_description<T: serde::de::DeserializeOwned>(code: &str) -> Result<T, String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(code.trim()).map_err(err)?;
    serde_json::from_slice(&bytes).map_err(err)
}

fn encode_chunk(transfer: &str, offset: u64, chunk: &[u8]) -> Vec<u8> {
    let mut frame = vec![0u8; ID_BYTES];
    let id = &transfer.as_bytes()[..transfer.len().min(ID_BYTES)];
    frame[..id.len()].copy_from_slice(id);
    frame.extend_from_slice(&(offset as f64).to_le_bytes());
    frame.extend_from_slice(chunk);
    frame
}

fn decode_chunk(frame: &[u8]) -> Option<(&str, u64, &[u8])> {
    let (header, chunk) = frame.split_at_checked(HEADER_BYTES)?;
    let id = header[..ID_BYTES].split(|b| *b == 0).next()?;
    let offset = f64::from_le_bytes(header[ID_BYTES..].try_into().ok()?);
    Some((std::str::from_utf8(id).ok()?, offset as u64, chunk))
}

/// The path peers see, inside the shared folder.
fn rel_path(track: &TrackMetadata) -> String {
    if track.folder.is_empty() { track.filename.clone() } else { format!("{}/{}", track.folder, track.filename) }
}

/// What of the library gets published.
pub fn published(library: &[Scanned]) -> &[Scanned] {
    &library[..library.len().min(PAGE_TRACKS * MAX_PAGES)]
}

/// Our catalog's pages, each with the contract room it goes to, in the order to publish them: the last page first. A
/// reader starts at page 0 and stops at a page that is missing, not full, or older than page 0, so all of one publish
/// carry the same time. Local paths stay out of it.
pub fn catalog(peer_id: &str, username: &str, library: &[Scanned]) -> Vec<(String, Value)> {
    let ts = now_ms();
    let mut pages: Vec<&[Scanned]> = published(library).chunks(PAGE_TRACKS).collect();
    if pages.is_empty() {
        pages.push(&[]); // sharing nothing any more has to be said too
    }
    let room = |n: usize| if n == 0 { format!("spore-catalog:{peer_id}") } else { format!("spore-catalog:{peer_id}:{n}") };
    pages.into_iter().enumerate().rev().map(|(n, page)| (room(n), catalog_page(peer_id, username, ts, page))).collect()
}

fn catalog_page(peer_id: &str, username: &str, ts: u64, page: &[Scanned]) -> Value {
    let tracks: Vec<Value> = page
        .iter()
        .map(|Scanned { track: t, .. }| {
            json!({ "filename": rel_path(t), "title": t.title, "artist": t.artist, "album": t.album, "genre": t.genre,
                    "year": t.year, "duration_secs": t.duration_secs, "bitrate_kbps": t.bitrate_kbps, "sample_rate": t.sample_rate,
                    "format": t.format, "size_bytes": t.size_bytes, "blake3_hash": t.blake3_hash })
        })
        .collect();
    json!({ "peers": {}, "signals": {}, "catalog": { "peer_id": peer_id, "username": username, "ts": ts, "tracks": tracks } })
}

impl P2p {
    pub fn new(freenet: Freenet) -> P2p {
        P2p {
            freenet,
            rtc: RtcState::default(),
            node_process: RtcNodeState::default(),
            node: Default::default(),
            peers: Default::default(),
            links: Default::default(),
            next_link: AtomicU64::new(0),
            connecting: Default::default(),
            slots: Default::default(),
            offers: Default::default(),
            downloads: Default::default(),
            uploads: Default::default(),
            transfers: Default::default(),
            changed: watch::channel(0).0,
            announce: Notify::new(),
        }
    }

    pub fn transfers(&self) -> Vec<Transfer> {
        self.transfers.lock().expect("transfers lock").clone()
    }

    /// rtc-node mustn't outlive us.
    pub async fn stop(&self) {
        self.node_process.kill();
    }

    fn list(&self, transfer: Transfer) {
        let mut transfers = self.transfers.lock().expect("transfers lock");
        transfers.retain(|t| t.id != transfer.id);
        transfers.insert(0, transfer);
        let mut finished = 0;
        transfers.retain(|t| !t.finished() || { finished += 1; finished <= MAX_FINISHED });
        self.changed.send_modify(|n| *n += 1);
    }

    /// Changes a listed transfer; `change` says whether the UI should hear of it.
    fn update(&self, id: &str, change: impl FnOnce(&mut Transfer) -> bool) {
        if let Some(t) = self.transfers.lock().expect("transfers lock").iter_mut().find(|t| t.id == id)
            && change(t)
        {
            self.changed.send_modify(|n| *n += 1);
        }
    }

    fn fail(&self, id: &str, error: String) {
        self.update(id, |t| {
            (t.status, t.speed_bps, t.error) = ("failed", 0.0, Some(error));
            true
        });
    }

    pub fn clear_finished(&self) {
        self.transfers.lock().expect("transfers lock").retain(|t| !t.finished());
        self.changed.send_modify(|n| *n += 1);
    }

    async fn send(&self, link: &Link, text: bool, bytes: &[u8]) -> Result<(), String> {
        match link {
            Link::Webrtc { peer, channel } => rtc::send_message(&self.rtc, *peer, *channel, text, bytes).await,
            Link::Libp2p(sender) => sender.send(&[&[text as u8], bytes].concat()).await,
        }
    }

    async fn send_json(&self, link: &Link, message: Value) -> Result<(), String> {
        self.send(link, true, message.to_string().as_bytes()).await
    }

    async fn close(&self, link: &Link) {
        match link {
            Link::Webrtc { peer, .. } => drop(rtc::close_peer(&self.rtc, *peer).await),
            Link::Libp2p(sender) => sender.close().await,
        }
    }

    fn link(&self, peer: &str) -> Option<Link> {
        self.links.lock().expect("links lock").get(peer).map(|(_, link)| link.clone())
    }

    /// Ends an upload, if it's one to `peer`.
    fn end_upload(&self, peer: &str, id: &str, result: Result<(), String>) {
        let mut uploads = self.uploads.lock().expect("uploads lock");
        if uploads.get(id).is_some_and(|u| u.peer == peer)
            && let Some(upload) = uploads.remove(id)
        {
            let _ = upload.ended.send(result);
        }
    }

    fn download(&self, id: &str) -> Option<Arc<Download>> {
        self.downloads.lock().expect("downloads lock").get(id).cloned()
    }
}

/// Starts everything that runs in the background.
pub fn start(daemon: &Arc<Daemon>, config: &Config) {
    tokio::spawn(daemon.clone().follow_directory());
    tokio::spawn(daemon.clone().keep_announced());
    if config.libp2p {
        let settings = rtc_node::Libp2pSettings { relays: config.relays.clone(), relay_for_others: false, onion_only: false };
        tokio::spawn(daemon.clone().run_node(settings));
    }
}

impl Daemon {
    /// Keeps the directory current and answers what peers leave there for us.
    async fn follow_directory(self: Arc<Self>) {
        let mut handled: HashSet<String> = HashSet::new();
        let mut online = None;
        loop {
            let state = self.p2p.freenet.state(DIRECTORY_ROOM, online != Some(true)).await;
            if online != Some(state.is_ok()) {
                online = Some(state.is_ok());
                match &state {
                    Ok(_) => {
                        log!("connected to the Freenet node");
                        self.p2p.announce.notify_one();
                    }
                    Err(e) => log!("{e}; trying again every {} s", RECONNECT.as_secs()),
                }
            }
            match state.map(|s| s.map(|s| Directory::parse(&s))) {
                Ok(Some(Ok(directory))) => {
                    handled.retain(|id| directory.signals.contains_key(id));
                    for (id, signal) in directory.signals {
                        if signal.to_peer == self.peer_id
                            && signal.offer.is_some()
                            && signal.answer.is_none()
                            && signal.created_at + MAX_CLOCK_SKEW_MS > now_ms()
                            && handled.insert(id.clone())
                        {
                            tokio::spawn(self.clone().accept_offer(signal));
                        } else if signal.from_peer == self.peer_id
                            && let Some(answer) = signal.answer
                            && let Some(waiting) = self.p2p.offers.lock().expect("offers lock").remove(&id)
                        {
                            let _ = waiting.send(answer);
                        }
                    }
                    *self.p2p.peers.lock().expect("peers lock") = directory.peers;
                }
                Ok(Some(Err(e))) => log!("{e}"),
                Ok(None) => {}
                Err(_) => tokio::time::sleep(RECONNECT - POLL).await,
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Our entry, again every so often: that is how peers tell we're online.
    async fn keep_announced(self: Arc<Self>) {
        loop {
            let _ = tokio::time::timeout(PRESENCE, self.p2p.announce.notified()).await;
            let library = self.library();
            let shared = published(&library);
            let mut entry = json!({ "peer_id": self.peer_id, "username": self.config().username, "track_count": shared.len(),
                                    "total_bytes": shared.iter().map(|s| s.track.size_bytes).sum::<u64>(), "ts": now_ms() });
            let node = self.p2p.node.lock().expect("node lock").clone();
            if let Some(node) = node {
                let hint = node.hint();
                // Too long to publish: peers find us by PeerId alone, just more slowly. (A hint is ASCII.)
                let addrs: Vec<&str> = if hint.len() > MAX_ADDRS * MAX_ADDR_LEN || !hint.is_ascii() {
                    vec![]
                } else {
                    hint.as_bytes().chunks(MAX_ADDR_LEN).map(|c| std::str::from_utf8(c).expect("ASCII")).collect()
                };
                entry["libp2p"] = json!({ "libp2p_id": node.peer_id(), "addrs": addrs });
            }
            let state = json!({ "peers": { &self.peer_id: entry }, "signals": {} });
            if let Err(e) = self.p2p.freenet.put_or_update(DIRECTORY_ROOM, &state).await {
                log!("announcing ourselves failed: {e}");
            }
        }
    }

    /// Runs rtc-node and takes channels from peers, starting over when it goes.
    async fn run_node(self: Arc<Self>, settings: rtc_node::Libp2pSettings) {
        let (state_dir, bin_dir) = (self.data_dir.join("libp2p"), self.data_dir.join("rtc-node"));
        loop {
            let session = async {
                // The origin only matters to browsers: a native client sends none.
                let started = rtc_node::start(&self.p2p.node_process, &state_dir, &bin_dir, &settings, "http://127.0.0.1").await?;
                started.warnings.iter().for_each(|w| log!("{w}"));
                let node = node::Node::connect(&started.url, &started.token).await?;
                let incoming = node.register(P2P_PROTOCOL).await?;
                Ok::<_, String>((node, incoming))
            };
            match session.await {
                Ok((node, mut incoming)) => {
                    log!("libp2p up as {}", node.peer_id());
                    *self.p2p.node.lock().expect("node lock") = Some(node.clone());
                    self.p2p.announce.notify_one();
                    while let Some(channel) = incoming.recv().await {
                        tokio::spawn(self.clone().accept_channel(channel));
                    }
                    node.closed().await;
                    *self.p2p.node.lock().expect("node lock") = None;
                    log!("rtc-node is gone; starting it again");
                }
                Err(e) => log!("libp2p didn't start (peers can still use WebRTC): {e}"),
            }
            tokio::time::sleep(RECONNECT).await;
        }
    }

    /// The first message is the opener's Spore id: only a claim, so it has to match the directory if that knows it.
    async fn accept_channel(self: Arc<Self>, mut channel: node::Channel) {
        let label = tokio::time::timeout(HANDSHAKE_TIMEOUT, channel.recv()).await.ok().flatten();
        let peer = label.and_then(|l| String::from_utf8(l).ok()).and_then(|l| l.strip_prefix(LIBP2P_LABEL).map(str::to_owned));
        let known = peer.as_ref().and_then(|p| self.p2p.peers.lock().expect("peers lock").get(p)?.libp2p.clone());
        match peer {
            Some(peer) if known.as_ref().is_none_or(|k| k.libp2p_id == channel.peer) => {
                let link = Link::Libp2p(channel.sender.clone());
                self.serve(peer, link, Source::Libp2p(channel)).await;
            }
            _ => channel.sender.close().await,
        }
    }

    async fn accept_offer(self: Arc<Self>, signal: Signal) {
        let answer = async {
            let (events, rx) = webrtc_events();
            let peer = rtc::new_peer(&self.p2p.rtc, vec![STUN.into()], events).await?;
            // Closes the peer too, if it never connects.
            tokio::spawn(self.clone().run_webrtc(signal.from_peer.clone(), peer, rx, None));
            rtc::set_remote_description(&self.p2p.rtc, peer, decode_description(signal.offer.as_deref().unwrap_or_default())?).await?;
            let answer = encode_description(&rtc::create_answer(&self.p2p.rtc, peer).await?)?;
            let id = signal.signal_id.clone();
            let signal = Signal { answer: Some(answer), ts: now_ms(), ..signal.clone() };
            self.p2p.freenet.put_or_update(DIRECTORY_ROOM, &json!({ "peers": {}, "signals": { id: signal } })).await
        };
        if let Err(e) = answer.await {
            log!("answering {} failed: {e}", signal.from_peer);
        }
    }

    /// Follows a WebRTC connection from its first channel to its end.
    async fn run_webrtc(self: Arc<Self>, remote: String, peer: u32, mut rx: mpsc::UnboundedReceiver<InvokeResponseBody>, mut opened: Option<oneshot::Sender<Link>>) {
        let mut messages: Option<(u16, mpsc::UnboundedSender<(bool, Vec<u8>)>)> = None;
        let deadline = tokio::time::Instant::now() + 2 * HANDSHAKE_TIMEOUT;
        loop {
            let event = match &messages {
                None => tokio::time::timeout_at(deadline, rx.recv()).await.ok().flatten(),
                Some(_) => rx.recv().await,
            };
            match event {
                Some(InvokeResponseBody::Json(event)) => {
                    let event: Value = serde_json::from_str(&event).unwrap_or_default();
                    match event["type"].as_str() {
                        Some("open") if messages.is_none() => {
                            let channel = event["channel"].as_u64().unwrap_or(0) as u16;
                            let (tx, source) = mpsc::unbounded_channel();
                            messages = Some((channel, tx));
                            let link = Link::Webrtc { peer, channel };
                            tokio::spawn(self.clone().serve(remote.clone(), link.clone(), Source::Webrtc(source)));
                            if let Some(opened) = opened.take() {
                                let _ = opened.send(link);
                            }
                        }
                        Some("close") => break,
                        // A peer that just vanishes never closes its channel.
                        Some("connectionState") if matches!(event["state"].as_str(), Some("failed" | "closed")) => break,
                        _ => {}
                    }
                }
                // [channel: u16][is text: u8][payload]
                Some(InvokeResponseBody::Raw(frame)) => {
                    if let (Some((channel, tx)), Some((head, data))) = (&messages, frame.split_first_chunk::<3>())
                        && u16::from_be_bytes([head[0], head[1]]) == *channel
                    {
                        let _ = tx.send((head[2] == 1, data.to_vec()));
                    }
                }
                None => break,
            }
        }
        let _ = rtc::close_peer(&self.p2p.rtc, peer).await;
    }

    /// Handles what a peer sends until its channel ends.
    async fn serve(self: Arc<Self>, remote: String, link: Link, mut source: Source) {
        let number = self.p2p.next_link.fetch_add(1, Ordering::Relaxed);
        self.p2p.links.lock().expect("links lock").insert(remote.clone(), (number, link.clone()));
        while let Some((text, bytes)) = source.next().await {
            if text {
                if let Ok(message) = serde_json::from_slice(&bytes) {
                    self.on_message(&remote, &link, number, message).await;
                }
            } else {
                self.on_chunk(&remote, &link, bytes).await;
            }
        }
        let unfinished: Vec<Upload> = self.p2p.uploads.lock().expect("uploads lock").extract_if(|_, u| u.link == number).map(|(_, u)| u).collect();
        for upload in unfinished {
            let _ = upload.ended.send(Err("Peer connection closed before the download finished".into()));
        }
        {
            let mut links = self.p2p.links.lock().expect("links lock");
            if links.get(&remote).is_none_or(|(n, _)| *n != number) {
                return; // replaced by a newer one, which the downloads use
            }
            links.remove(&remote);
        }
        for download in self.p2p.downloads.lock().expect("downloads lock").values().filter(|d| d.peer == remote) {
            let _ = download.events.send(Event::Done(Err("Peer connection closed".to_string().into())));
        }
    }

    async fn on_message(self: &Arc<Self>, remote: &str, link: &Link, number: u64, message: Value) {
        let Some(id) = message["transferId"].as_str().map(str::to_owned) else { return };
        match message["type"].as_str() {
            Some("request_file") => {
                let hash = message["blake3_hash"].as_str().unwrap_or_default();
                let track = self.library().iter().find(|s| s.track.blake3_hash == hash).map(|s| s.track.clone());
                let offset = message["offset"].as_u64().unwrap_or(0);
                let confirms = message["confirms"].as_bool().unwrap_or(false);
                match track {
                    Some(track) => {
                        let (ended, end) = oneshot::channel();
                        // Here, not in the task: a cancel may be the next message.
                        self.p2p.uploads.lock().expect("uploads lock").insert(id.clone(), Upload { peer: remote.into(), link: number, ended });
                        tokio::spawn(self.clone().upload(remote.into(), link.clone(), id, track, offset, confirms, end));
                    }
                    None => drop(self.p2p.send_json(link, json!({ "type": "file_error", "transferId": id, "error": "Track not found on peer" })).await),
                }
            }
            Some("cancel_file") => self.p2p.end_upload(remote, &id, Err("Cancelled by the peer".into())),
            Some("file_result") => {
                let result = message["error"].as_str().map_or(Ok(()), |e| Err(format!("The peer couldn't save it: {e}")));
                self.p2p.end_upload(remote, &id, result);
            }
            Some("file_done") => {
                let Some(download) = self.p2p.download(&id).filter(|d| d.peer == remote && !d.failed.load(Ordering::Relaxed)) else { return };
                // Every chunk before this message is on disk: they're written in order, here.
                let (dir, name, hash) = (self.download_dir.to_string_lossy().into_owned(), rel_path(&download.track), download.track.blake3_hash.clone());
                let result = crate::blocking(move || transfers::finalize_download(&dir, &name, &hash)).await;
                let mut outcome = json!({ "type": "file_result", "transferId": id });
                if let Err(e) = &result {
                    outcome["error"] = json!(e);
                }
                let _ = self.p2p.send_json(link, outcome).await;
                let result = result.map_err(|error| Failure { error, fatal: false, restart: true });
                let _ = download.events.send(Event::Done(result));
            }
            Some("file_error") => {
                let Some(download) = self.p2p.download(&id).filter(|d| d.peer == remote) else { return };
                let error = message["error"].as_str().unwrap_or("Remote peer failed to send file").to_owned();
                let fatal = message["fatal"].as_bool().unwrap_or(false) || error == "Track not found on peer";
                let _ = download.events.send(Event::Done(Err(Failure { error, fatal, restart: false })));
            }
            _ => {}
        }
    }

    /// Sends a file. Like the app's, it's complete once the peer says it has it; older peers don't (`confirms`).
    #[allow(clippy::too_many_arguments)]
    async fn upload(self: Arc<Self>, remote: String, link: Link, id: String, track: TrackMetadata, from: u64, confirms: bool, mut end: oneshot::Receiver<Result<(), String>>) {
        log!("sending {} to {remote}", rel_path(&track));
        self.p2p.list(Transfer::new("upload", &id, track.clone(), &remote, &remote, from));
        let sent = async {
            // Edited since the scan (tags, say), it can't match the hash the peer checks: don't send it all for nothing.
            let path = track.path.clone();
            if crate::blocking(move || crate::scanner::hash_file_blake3(path)).await? != track.blake3_hash {
                return Err(FILE_CHANGED.to_string());
            }
            let mut offset = from;
            while offset < track.size_bytes {
                match end.try_recv() {
                    Err(oneshot::error::TryRecvError::Empty) => {}
                    ended => return Ok(Some(ended.ok())),
                }
                let path = track.path.clone();
                let chunk = crate::blocking(move || transfers::read_file_chunk(&path, offset, CHUNK_SIZE)).await?;
                if chunk.is_empty() {
                    break; // shorter than when it was scanned: the peer's hash check will tell
                }
                self.p2p.send(&link, false, &encode_chunk(&id, offset, &chunk)).await?;
                offset += chunk.len() as u64;
                self.p2p.update(&id, |t| t.progress(offset));
            }
            self.p2p.send_json(&link, json!({ "type": "file_done", "transferId": id, "blake3_hash": track.blake3_hash })).await?;
            Ok::<_, String>(None)
        };
        // `None`: a new request for this transfer took over, and its row with it.
        let ended = match sent.await {
            Ok(Some(ended)) => ended,
            Ok(None) if confirms => end.await.ok(),
            sent => {
                let sent = sent.map(|_| ());
                if let Err(e) = &sent {
                    let _ = self.p2p.send_json(&link, json!({ "type": "file_error", "transferId": id, "error": e, "fatal": e == FILE_CHANGED })).await;
                }
                self.p2p.end_upload(&remote, &id, sent);
                end.await.ok()
            }
        };
        match ended {
            Some(Ok(())) => {
                log!("sent {} to {remote}", rel_path(&track));
                self.p2p.update(&id, |t| {
                    (t.status, t.progress_percent, t.transferred_bytes, t.eta_secs) = ("completed", 100.0, t.track.size_bytes, 0);
                    true
                });
            }
            Some(Err(e)) => {
                log!("sending {} to {remote} stopped: {e}", rel_path(&track));
                self.p2p.fail(&id, e);
            }
            None => {}
        }
    }

    async fn on_chunk(&self, remote: &str, link: &Link, frame: Vec<u8>) {
        let Some((id, offset, chunk)) = decode_chunk(&frame) else { return };
        let Some(download) = self.p2p.download(id).filter(|d| d.peer == remote && !d.cancelled.load(Ordering::Relaxed) && !d.failed.load(Ordering::Relaxed)) else { return };
        let received = download.received.load(Ordering::Relaxed);
        let end = received + chunk.len() as u64;
        // Channels are ordered, so anything else is a peer that writes where it shouldn't, or without end.
        let written = if offset != received || end > download.track.size_bytes {
            Err(Failure { error: "The peer sent something other than the file".into(), fatal: false, restart: true })
        } else {
            let (dir, name, data) = (self.download_dir.to_string_lossy().into_owned(), rel_path(&download.track), chunk.to_vec());
            crate::blocking(move || transfers::write_file_chunk(&dir, &name, offset, &data)).await.map_err(Failure::from)
        };
        let _ = match written {
            Ok(_) => {
                download.received.store(end, Ordering::Relaxed);
                download.events.send(Event::Progress)
            }
            Err(e) => {
                download.failed.store(true, Ordering::Relaxed);
                let _ = self.p2p.send_json(link, json!({ "type": "file_result", "transferId": id, "error": e.error })).await;
                // Stops older peers, which don't know file_result.
                let _ = self.p2p.send_json(link, json!({ "type": "cancel_file", "transferId": id })).await;
                download.events.send(Event::Done(Err(e)))
            }
        };
    }

    /// The channel to `peer`, connecting first if there's none: over libp2p where both have it, else WebRTC.
    async fn connect(self: &Arc<Self>, peer: &str) -> Result<Link, String> {
        let turn = self.p2p.connecting.lock().expect("connecting lock").entry(peer.into()).or_default().clone();
        let _turn = turn.lock().await;
        if let Some(link) = self.p2p.link(peer) {
            return Ok(link);
        }
        let node = self.p2p.node.lock().expect("node lock").clone();
        let info = self.p2p.peers.lock().expect("peers lock").get(peer).and_then(|p| p.libp2p.clone());
        if let (Some(node), Some(info)) = (node, info) {
            let open = async {
                let channel = node.open(&info.libp2p_id, P2P_PROTOCOL, info.hint().as_deref()).await?;
                channel.sender.send(format!("{LIBP2P_LABEL}{}", self.peer_id).as_bytes()).await?;
                Ok::<_, String>(channel)
            };
            match open.await {
                Ok(channel) => {
                    let link = Link::Libp2p(channel.sender.clone());
                    tokio::spawn(self.clone().serve(peer.into(), link.clone(), Source::Libp2p(channel)));
                    return Ok(link);
                }
                Err(e) => log!("libp2p connection to {peer} failed, trying WebRTC: {e}"),
            }
        }
        self.offer(peer).await
    }

    async fn offer(self: &Arc<Self>, to: &str) -> Result<Link, String> {
        let (events, rx) = webrtc_events();
        let peer = rtc::new_peer(&self.p2p.rtc, vec![STUN.into()], events).await?;
        let created_at = now_ms();
        let id = format!("{}__{to}__{created_at}", self.peer_id);
        let handshake = async {
            rtc::create_data_channel(&self.p2p.rtc, peer, "spore-p2p".into(), true).await?;
            let offer = encode_description(&rtc::create_offer(&self.p2p.rtc, peer).await?)?;
            let (opened, open) = oneshot::channel();
            tokio::spawn(self.clone().run_webrtc(to.into(), peer, rx, Some(opened)));
            let (tx, answered) = oneshot::channel();
            self.p2p.offers.lock().expect("offers lock").insert(id.clone(), tx);
            let signal = Signal { signal_id: id.clone(), from_peer: self.peer_id.clone(), to_peer: to.into(), created_at, offer: Some(offer), answer: None, ts: created_at };
            self.p2p.freenet.put_or_update(DIRECTORY_ROOM, &json!({ "peers": {}, "signals": { &id: signal } })).await?;
            let late = |_| "Peer did not answer P2P handshake in time".to_string();
            let answer = tokio::time::timeout(HANDSHAKE_TIMEOUT, answered).await.map_err(late)?.map_err(err)?;
            rtc::set_remote_description(&self.p2p.rtc, peer, decode_description(&answer)?).await?;
            tokio::time::timeout(HANDSHAKE_TIMEOUT, open).await.map_err(late)?.map_err(|_| "Could not connect to the peer".to_string())
        };
        let result = handshake.await;
        if result.is_err() {
            self.p2p.offers.lock().expect("offers lock").remove(&id);
            let _ = rtc::close_peer(&self.p2p.rtc, peer).await;
        }
        result
    }

    /// Downloads `track` from `peer` into the download folder, with retries; `from` resumes a partial file.
    pub fn download(self: &Arc<Self>, id: String, peer: String, peer_user: &str, track: TrackMetadata, from: u64) {
        let (events, rx) = mpsc::unbounded_channel();
        let download = Arc::new(Download { peer: peer.clone(), track: track.clone(), received: from.into(), cancelled: false.into(), failed: false.into(), events });
        {
            let mut downloads = self.p2p.downloads.lock().expect("downloads lock");
            if downloads.contains_key(&id) {
                return; // a second click
            }
            downloads.insert(id.clone(), download.clone());
        }
        self.p2p.list(Transfer { status: "queued", ..Transfer::new("download", &id, track, peer_user, &peer, from) });
        let daemon = self.clone();
        tokio::spawn(async move {
            daemon.run_download(&id, &download, rx).await;
            daemon.p2p.downloads.lock().expect("downloads lock").remove(&id);
        });
    }

    async fn run_download(self: &Arc<Self>, id: &str, download: &Download, mut events: mpsc::UnboundedReceiver<Event>) {
        let slots = self.p2p.slots.lock().expect("slots lock").entry(download.peer.clone()).or_insert_with(|| Arc::new(Semaphore::new(DOWNLOADS_PER_PEER))).clone();
        let _slot = slots.acquire().await;
        if download.cancelled.load(Ordering::Relaxed) {
            return;
        }
        for attempt in 1.. {
            let failure = match self.fetch(id, download, &mut events).await {
                _ if download.cancelled.load(Ordering::Relaxed) => return,
                Ok(path) => {
                    log!("downloaded {path}");
                    return self.p2p.update(id, |t| {
                        (t.status, t.progress_percent, t.transferred_bytes, t.eta_secs) = ("completed", 100.0, t.track.size_bytes, 0);
                        t.local_path = Some(path);
                        true
                    });
                }
                Err(failure) => failure,
            };
            if failure.fatal || attempt > MAX_RETRIES {
                return self.p2p.fail(id, failure.error);
            }
            let delay = 1 << attempt; // 2, 4, 8 s
            self.p2p.update(id, |t| {
                (t.status, t.speed_bps, t.error) = ("queued", 0.0, Some(format!("Retry {attempt}/{MAX_RETRIES} in {delay}s: {}", failure.error)));
                true
            });
            tokio::time::sleep(Duration::from_secs(delay)).await;
            if download.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if failure.restart {
                download.received.store(0, Ordering::Relaxed);
                self.remove_part(&download.track);
            }
            while events.try_recv().is_ok() {} // about the attempt that failed
        }
    }

    async fn fetch(self: &Arc<Self>, id: &str, download: &Download, events: &mut mpsc::UnboundedReceiver<Event>) -> Result<String, Failure> {
        let link = self.connect(&download.peer).await?;
        if download.cancelled.load(Ordering::Relaxed) {
            return Err("Cancelled".to_string().into());
        }
        let offset = download.received.load(Ordering::Relaxed);
        download.failed.store(false, Ordering::Relaxed);
        self.p2p.send_json(&link, json!({ "type": "request_file", "transferId": id, "blake3_hash": download.track.blake3_hash, "offset": offset, "confirms": true })).await?;
        loop {
            match tokio::time::timeout(STALL_TIMEOUT, events.recv()).await {
                Ok(Some(Event::Progress)) => self.p2p.update(id, |t| t.progress(download.received.load(Ordering::Relaxed))),
                Ok(Some(Event::Done(result))) => return result,
                Ok(None) => return Err("Cancelled".to_string().into()),
                Err(_) => {
                    self.p2p.close(&link).await; // the next attempt connects anew
                    return Err("The peer stopped sending".to_string().into());
                }
            }
        }
    }

    fn remove_part(&self, track: &TrackMetadata) {
        if let Err(e) = transfers::cancel_download_part(&self.download_dir.to_string_lossy(), &rel_path(track)) {
            log!("{e}");
        }
    }

    /// Starts a failed download again from what is on disk.
    pub fn retry(self: &Arc<Self>, id: &str) {
        let failed = self.p2p.transfers().into_iter().find(|t| t.id == id && t.r#type == "download" && t.status == "failed");
        if let Some(t) = failed {
            self.download(t.id, t.peer_id, &t.peer_user, t.track, t.transferred_bytes);
        }
    }

    /// Stops a transfer and takes it off the list. A download's partial file goes too.
    pub async fn cancel(self: &Arc<Self>, id: &str) {
        let transfer = {
            let mut transfers = self.p2p.transfers.lock().expect("transfers lock");
            transfers.iter().position(|t| t.id == id).map(|at| transfers.remove(at))
        };
        self.p2p.changed.send_modify(|n| *n += 1);
        let Some(transfer) = transfer.filter(|t| t.status != "completed") else { return };
        if transfer.r#type == "upload" {
            if let Some(link) = self.p2p.link(&transfer.peer_id)
                && !transfer.finished()
            {
                let _ = self.p2p.send_json(&link, json!({ "type": "file_error", "transferId": id, "error": "Cancelled by the peer" })).await;
            }
            self.p2p.end_upload(&transfer.peer_id, id, Err("Cancelled".into()));
            return;
        }
        if let Some(download) = self.p2p.download(id) {
            download.cancelled.store(true, Ordering::Relaxed);
            let _ = download.events.send(Event::Done(Err("Cancelled".to_string().into())));
            if let Some(link) = self.p2p.link(&download.peer) {
                let _ = self.p2p.send_json(&link, json!({ "type": "cancel_file", "transferId": id })).await;
            }
        }
        self.remove_part(&transfer.track);
    }
}

fn webrtc_events() -> (Channel<InvokeResponseBody>, mpsc::UnboundedReceiver<InvokeResponseBody>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let channel = Channel::new(move |body| {
        let _ = tx.send(body);
        Ok(())
    });
    (channel, rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(n: usize) -> Vec<Scanned> {
        let track = json!({ "path": "/secret/a/b.mp3", "filename": "b.mp3", "folder": "a", "title": "t", "artist": "", "album": "", "genre": "",
                            "year": null, "duration_secs": 1, "bitrate_kbps": null, "sample_rate": null, "format": "MP3", "size_bytes": 1, "blake3_hash": "h" });
        vec![Scanned { modified_ms: 0, track: serde_json::from_value(track).unwrap() }; n]
    }

    #[test]
    fn a_big_library_is_published_in_pages_last_first() {
        let pages = catalog("me", "Me", &library(4001));
        let shape: Vec<_> = pages.iter().map(|(room, page)| (room.as_str(), page["catalog"]["tracks"].as_array().unwrap().len())).collect();
        assert_eq!(shape, [("spore-catalog:me:2", 1), ("spore-catalog:me:1", 2000), ("spore-catalog:me", 2000)]);
        assert!(pages.iter().all(|(_, p)| p["catalog"]["ts"] == pages[0].1["catalog"]["ts"]));
        assert_eq!(pages[0].1["catalog"]["tracks"][0]["filename"], "a/b.mp3");
        assert!(!pages[0].1.to_string().contains("secret"), "local paths aren't published");
        assert_eq!(catalog("me", "Me", &[]).len(), 1, "an empty library replaces what was published");
        assert_eq!(catalog("me", "Me", &library(PAGE_TRACKS * MAX_PAGES + 1)).len(), MAX_PAGES);
    }

    #[test]
    fn chunk_frames_match_the_apps() {
        let frame = encode_chunk("dl-1", 65536, &[1, 2, 3]);
        assert_eq!(frame.len(), 72 + 3);
        assert_eq!(&frame[..5], b"dl-1\0");
        assert_eq!(&frame[64..72], &65536f64.to_le_bytes());
        assert_eq!(decode_chunk(&frame), Some(("dl-1", 65536, &[1u8, 2, 3][..])));
        assert_eq!(decode_chunk(&frame[..71]), None);
    }
}
