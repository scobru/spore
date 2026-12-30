# 🍄 Spore — Architecture & Technical Specifications

This document outlines the internal architecture, network mechanics, and design principles behind **Spore**.

---

## The stack in plain words

Freenet is how peers **find** each other; WebRTC or libp2p-rtc is how they **talk**. Files and audio never go through Freenet.

| Piece | Its job in Spore | Without it |
| :--- | :--- | :--- |
| **Freenet** (a node you run, `127.0.0.1:7509`) | The shared notice board: who is online, what each peer shares, the #lobby chat, radio rooms, and the messages two peers exchange to set up a connection. | No search, downloads, lobby or `spore:radio:` links. Radio still works through invite codes. |
| **WebRTC** (fallback) | A direct line between two peers, for when libp2p doesn't connect them. Uses the webview's own WebRTC, or a Rust one built into Spore where the webview has none (Linux). | Only peers on libp2p can be reached. |
| **libp2p-rtc** (default) | The line between two peers, for files and radio. It can also go through a relay or Tor when a direct connection fails, and one relay can carry a radio broadcast to many listeners. Spore downloads and runs it as a separate program, `rtc-node`. | WebRTC takes over: direct connections only. |
| **Tauri + Rust** | The desktop app: scans folders, reads tags, hashes, reads and writes files. | – |
| **React** | The interface. The peer-to-peer logic runs here too (`src/lib/`). | – |
| **BLAKE3** | Each file's fingerprint: the name it is requested by, and the check that the download arrived intact. | – |

**What happens when you download a track:**

1. The other peer published its list of tracks on Freenet. Spore fetched it, and your search runs on your own computer over the lists it fetched.
2. Spore opens a connection to that peer, over libp2p if it can. Over WebRTC, the two sides swap an offer and an answer through Freenet, with a public STUN server (Google's) telling each its public address. Over libp2p, Spore dials the peer ID and addresses from the peer's Freenet entry.
3. Spore asks for the file by its BLAKE3 hash, and the peer sends it over that connection in 32 KB chunks.
4. Spore checks the hash of the complete file, then moves it into your download folder.

---

## 1. High-Level Architecture Overview

Spore uses a dual-engine architecture: a high-performance **Rust native backend** for file I/O, audio tag parsing, and cryptographic hashing, coupled with a reactive **React 19 / TypeScript frontend** encapsulated within **Tauri v2**.

```
+--------------------------------------------------------------------------+
|                               TAURI SHELL                                |
|                                                                          |
|  +--------------------------------------------------------------------+  |
|  |                     FRONTEND (React 19 / Vite)                     |  |
|  |                                                                    |  |
|  |  [ Search Tab ]      [ Transfers Queue ]       [ Shares Manager ]  |  |
|  |                                                                    |  |
|  |  +--------------------------------------------------------------+  |  |
|  |  |                Docked Audio Player (HTML5 / Audio)           |  |  |
|  |  +--------------------------------------------------------------+  |  |
|  +-----------------------------------▲--------------------------------+  |
|                                      │                                   |
|                Tauri IPC Invocation  │  Asset Protocol Stream            |
|                (invoke<T>)           │  (asset:// / http://asset...)     |
|                                      │                                   |
|  +-----------------------------------▼--------------------------------+  |
|  |                      RUST BACKEND (src-tauri)                      |  |
|  |                                                                    |  |
|  |  * scanner.rs       Recursive directory traversal via `walkdir`    |  |
|  |  * lofty            Instant ID3/FLAC/Vorbis audio tag extraction   |  |
|  |  * blake3           SIMD-accelerated 256-bit chunk hashing         |  |
|  |  * Asset Protocol   Streaming local audio files with HTTP range    |  |
|  +--------------------------------------------------------------------+  |
+--------------------------------------▲-----------------------------------+
                                       │
                    Local RPC / WebSocket (Port 7509)
                                       │
+--------------------------------------▼-----------------------------------+
|                         LOCAL FREENET DAEMON                             |
|                                                                          |
|  * State contracts (WASM) that merge everyone's updates                  |
|  * Peer directory, track catalogs, connection signalling                 |
|  * Radio rooms and the #lobby                                            |
|  * No file contents or audio: those go peer to peer (section 4.2)        |
+--------------------------------------------------------------------------+
```

---

## 2. Native Rust Engine (`src-tauri/`)

### 2.1 File Traversal and Metadata Parsing (`scanner.rs`)
Traditional JavaScript file system traversal suffers from node-gyp native overhead and heavy garbage collection when scanning folders containing tens of thousands of tracks.

Spore executes all file discovery in compiled Rust:
- **`walkdir`**: Traverses directory trees with link-following and directory recursion.
- **`lofty`**: High-performance audio tagging crate supporting:
  - Lossless: **FLAC**, **WAV**, **AIFF**.
  - Compressed: **MP3**, **OGG (Vorbis)**, **OPUS**, **M4A (AAC)**.
  - Extracts title, artist, album, genre, recording year, audio duration (in seconds), bitrate, and sample rate.
- **`blake3`**: Hashes file contents with tree hashing, generating a cryptographic finger-print at disk read speeds (over 1 GB/s per core).

```rust
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TrackMetadata {
    pub path: String,
    pub filename: String,
    pub folder: String, // relative to the shared root
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub year: Option<u32>,
    pub duration_secs: u64,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub format: String,
    pub size_bytes: u64,
    pub blake3_hash: String,
}
```

### 2.2 Tauri Commands Exposed to Frontend
The full list is in `src-tauri/src/lib.rs`. The main ones for files:
1. **`scan_music_folder`**
   Scans the directory provided, reports progress as it goes, and returns the typed tracks to the frontend. Files whose size and modification time haven't changed since an earlier scan aren't read again: they come from `scan-cache.json` in the app's data folder.
2. **`compute_file_hash(file_path: String) -> Result<String, String>`**
   Computes the BLAKE3 hash for an individual file on disk.
3. **`read_file_chunk`**, **`write_file_chunk`**, **`finalize_download`**
   Read a chunk to upload, write a received one to a `.part` file, and check the finished file's BLAKE3 hash before renaming it.

---

## 3. Local Audio Streaming & The Asset Protocol

Loading and playing local media files (`D:\Music\song.mp3`) in a browser sandbox is restricted by browser security policies.

### 3.1 The Asset Protocol Pipeline
To stream audio directly without loading entire multi-megabyte files into memory or converting them to Base64, Spore uses Tauri's **Asset Protocol**:
1. When a user clicks **Play**, the frontend converts the local path using `convertFileSrc(track.path)` (macOS and Windows; for Linux see 3.2):
   ```typescript
   import { convertFileSrc } from '@tauri-apps/api/core';
   const assetUrl = convertFileSrc(track.path);
   // Produces: http://asset.localhost/D%3A%2FMusic%2Fsong.mp3
   ```
2. The HTML5 `<audio>` element requests this URL.
3. The native Tauri process intercepts the request, verifies that the path matches the permitted scope in `tauri.conf.json`:
   ```json
   "security": {
     "assetProtocol": {
       "enable": true,
       "scope": ["**", "**/*"]
     }
   }
   ```
4. Tauri streams the audio stream with standard HTTP Range requests (`206 Partial Content`), allowing smooth scrubbing and instant seeking across tracks.

### 3.2 Linux: A Loopback Server
On Linux, WebKitGTK hands media URLs to GStreamer, which can't open `asset://`. There `trackUrl()` (`src/lib/trackUrl.ts`) returns `http://127.0.0.1:<port>/<secret>?path=…` instead: a small HTTP server inside the app (`src-tauri/src/media.rs`), with Range support. The secret is new at every start and known only to Spore's page, so other programs and websites can't read files through it.

The AppImage also carries GStreamer's plugins (`bundleMediaFramework` in `tauri.conf.json`): the GStreamer it bundles can't load those of the user's system.

---

## 4. Freenet Integration & Data Transfer

Spore separates **Catalog Discovery** from **Data Transfer**: the first goes through Freenet, the second never does.

### 4.1 Catalog Discovery (Freenet Contracts)
- A user's shared library is published as a **catalog**: plain JSON with each track's relative path, tags, format, bitrate, duration, size and BLAKE3 hash.
- The **directory** (room `spore-p2p-directory-v1`) lists peers: a random peer ID made on first run, username, track count, last-seen time and, in libp2p mode, libp2p addresses. It keeps the 64 most recent peers and the 32 most recent connection signals.
- A peer that never chose a username is shown as `user_` plus the end of its peer ID; clients up to 0.7 publish `me_sovereign` for it, which is shown the same way.
- **No authentication**: entries aren't signed, so anyone can publish under any peer ID or username.
- A contract holds 2000 tracks, so a larger library spans several: page 0 in room `spore-catalog:<peer>`, page n in `spore-catalog:<peer>:<n>`, up to 50 pages (100 000 tracks). Pages of one publish share a `ts` and go out last first; readers stop at a page that is missing, not full, or older than page 0. Spore up to 0.6.4 reads only page 0.
- Search is local: Spore fetches the catalogs of peers seen in the last 10 minutes and filters them on the user's machine. Queries don't leave it.

### 4.2 Data Transfer Options

Both modes carry the same messages (`src/lib/freenetP2p.ts`): `request_file` with a BLAKE3 hash and an offset to resume from, then binary frames of 32 KB, then `file_done`. The receiver checks the whole file's hash; a mismatch starts it over. It answers with `file_result` (with an `error` if it couldn't save the file), and only then is the upload completed; its request says so with `confirms`, which Spore up to 0.7.4 doesn't send, so an upload to one of those is completed once sent. The sender hashes the file before sending: one edited since the scan is refused with a `fatal` `file_error`. At most 3 downloads run at once per peer.

#### WebRTC (fallback, `src/lib/rtc.ts`)
- **When**: the peer has no libp2p info, dialling it failed, or our rtc-node isn't up within 20 s. The daemon's web page has no rtc-node, so it's always on WebRTC (`spore_webrtc_only` in localStorage). There's no setting for it.
- **Signaling**: one SDP offer and one answer, with every ICE candidate included, exchanged through the directory contract.
- **Data Transfer**: a binary `RTCDataChannel`, encrypted by WebRTC itself (DTLS).
- **Backends**: the webview's `RTCPeerConnection`, or webrtc-rs (`src-tauri/src/rtc.rs`) where there is none. They work with each other.
- **NAT**: STUN only (`stun.l.google.com`), no TURN relay, so two peers behind strict NATs may fail to connect.
- **Privacy Note**: the peer sees your IP address. So can anyone reading the directory contract while the offer or answer is in it, since ICE candidates contain addresses and are not encrypted. A system-wide VPN hides it.

#### libp2p (default, `src/lib/libp2p.ts` + `src-tauri/src/rtc_node.rs`)
- Built on [libp2p-rtc](https://github.com/free-network/libp2p-rtc): direct connections, NAT hole punching, relays metered by signed byte receipts (repayable with proof-of-work), and a Tor fallback with an onion-only privacy mode.
- **Discovery**: each peer's directory entry (`PeerInfo.libp2p` in `p2p-contract`) carries its libp2p PeerId and addresses; peers dial each other directly, with no offer/answer round trip. Peers without libp2p info, or that can't be reached over libp2p, are reached over WebRTC (except in onion-only mode). The directory lookup needs Freenet, so only radio works without a node (through `lp2p:` invites).
- **Onion-only turns WebRTC off**, because its ICE candidates reveal the IP address: `createPeerConnection` (`src/lib/rtc.ts`), which every WebRTC connection goes through, refuses, and offers from other peers go unanswered. Peers that aren't on libp2p are out of reach in this mode. Plain web requests (the SporeFM hub, stream URLs, rtc-node updates) are not routed over Tor.
- **Radio**: invites are `lp2p:<PeerId+addrs>` and need no answer code; audio is Opus, published once through a relay that copies it to every listener (a libp2p-rtc replicator stream, whose ticket the invite carries), with a channel from each listener to the broadcaster as the fallback. One invite serves the whole station: each listener tunes in with a ticket it makes up. The broadcaster knows listeners by PeerId, from their channel and, on relays that say so, from the relay's `subscribed`/`unsubscribed` events. Over Freenet the broadcaster still answers each join with that invite, but a listener uses any invite already in the room instead of waiting. Radio messages (`/spore/radio/2`, and the relayed stream) start with a type byte: `0x00` then one Opus packet, `0x80` then station metadata as JSON (`station_name`, `genre`, `dj_name`, `now_playing`). The metadata is the relayed stream's header, which relays send each new listener first and current ones when it changes; direct listeners get it after their ticket and on change. Invites say `v: 2` and carry the stream's ticket as `stream2`, so older Spore, which reads only `stream`, tunes in directly on `/spore/radio/1` and gets bare Opus.

### 4.2.1 Contract upgrades (signed pointer)
- A Freenet contract key is `BLAKE3(code_hash ‖ params)`, so changing `p2p-contract` re-keys the directory. Clients find the current build through an author-signed **pointer contract** (freenet-core#5194; wire format from freenet-migrate's `contracts/pointer-contract`, reimplemented, not linked): `src/lib/contractPointer.ts` resolves it, `src-tauri/src/contract_pointer.rs` verifies records, and an anti-rollback floor (seeded with the bundled build) stops peers from serving an older one.
- **Releasing a changed contract**: rebuild `src/wasm/p2p_contract.wasm`, bump `BUNDLED_POINTER_VERSION` in `contractPointer.ts`, and publish the same version with the offline signing key: `node scripts/pointer.mjs publish --version N`. Clients on older builds then follow the pointer for reads and updates (creating a missing contract needs the new code, so they're asked to update).

### 4.3 Spore Radio (`radio-contract` + WebRTC)
- **Contract (`radio-contract/src/lib.rs` -> `src/wasm/radio_contract.wasm`)**: Keyed by UTF-8 `roomId` (e.g. `sp-...`). Holds `StationInfo` (`station_name`, `genre`, `dj_name`, `now_playing`, `live`, `ts`) and a bounded map of up to 16 `SignalEntry` records (`listener_id`, `joined_at`, `offer`, `answer`, `ts`) with a monotonic lattice merge (`join -> offer -> answer`).
- **Broadcaster (`FreenetRadioBroadcaster` in `src/lib/freenetRadio.ts`)**: Publishes/subscribes to the room contract over `ws://127.0.0.1:7509/v1/contract/command`, answers each joining listener (`createRadioOffer`) with the station's libp2p invite, or with a WebRTC offer if its own libp2p isn't working or the listener id starts with `webrtc-`, and completes WebRTC handshakes when answers arrive.
- **Listener (`FreenetRadioListener` in `src/lib/freenetRadio.ts`)**: Joins by `spore:radio:<roomId>`, posts a `SignalEntry`, automatically answers the broadcaster's offer (`joinRadioOffer`), and plays the incoming peer-to-peer `MediaStream` in `<audio>`. If libp2p fails, it joins again with a `webrtc-` id to ask for WebRTC.

### 4.4 Lobby (`lobby-contract` + `ChatView`)
- **Contract (`lobby-contract/src/lib.rs` -> `src/wasm/lobby_contract.wasm`)**: One global instance keyed by `spore-lobby-v1`. Holds immutable `ChatMessage`s (newest 200 kept, text <= 500 bytes) and one `PublicStation` per peer (newest `ts` wins; empty `link` = off air). Separate from the directory contract so changing it never re-keys the directory.
- **Client (`lobby` in `src/lib/freenetLobby.ts`)**: Shared singleton; subscribes on first use, polls every 10s, reconnects on drop. The Chat tab shows messages and live stations (`ts` < 2 min); RadioView's "List in #lobby" re-publishes the `spore:radio:` link every 30s while broadcasting.
- **No authentication**: anyone can post under any nick; treat it like an open IRC channel.

### 4.5 Daemon (`spore --daemon`, `src-tauri/src/daemon/`)
In the app the peer lives in the webview. The daemon has none, so it is a second implementation of the same protocol: **a change to the directory, signalling, catalog or transfer messages in `src/lib/freenetP2p.ts` / `libp2p.ts` needs the same change in `daemon/p2p.rs`** (e2e scenario `daemon` runs one against the other).
- `mod.rs`: the TOML config, scans (unchanged files by size and mtime keep their hash), the publish loop. `freenet.rs`: the Freenet client. `p2p.rs`: directory, signalling, uploads and downloads, over WebRTC (`rtc.rs`) and optionally libp2p. `node.rs`: the client for rtc-node's local API, from [freeseek](https://github.com/scobru/freeseek), as is the idea of the daemon.
- `web.rs` serves the app's own frontend, embedded in the binary. `src/lib/daemon.ts` stands in for Tauri's IPC there: commands go to `/api/invoke/<command>`, transfers come over SSE, local files from `/api/file`, and the page's Freenet client (search, chat, radio) through a WebSocket relay to the node. The page isn't a peer of its own: it shows and drives the daemon's.

---

## 5. Security Model

1. **Content Security Policy (CSP):**
   Set in `tauri.conf.json`. No script files load from other origins (inline ones are allowed). `connect-src` allows the local Freenet node and rtc-node, and any `https:`/`wss:` host (e.g. the SporeFM hub), so it does not restrict outbound connections to a list of hosts.
2. **Read-Only Scanner Scope:**
   The scanner in `scanner.rs` strictly performs read operations (`File::open`) during directory inspection. It never modifies, renames, or writes to shared source files. Only the tag editor and the liner notes editor write there, when the user saves.
3. **Transport Encryption:**
   WebRTC connections are encrypted with DTLS. What is published on Freenet (directory, catalogs, signalling, radio rooms, lobby) is public and unencrypted.
4. **Daemon web UI:**
   Off without a `web_password`, on loopback by default, plain HTTP. The session is an `HttpOnly`, `SameSite=Strict` cookie, requests from other origins are refused, and wrong passwords are checked one at a time, one per second. A logged-in user can share, and so read, whatever the daemon's user can: treat the password like a login to that account.

---

## 6. Content Policy & Copyright Compliance Architecture

Spore is architected strictly as an open, neutral, decentralized protocol designed for lawful file sharing and independent cultural archiving.

### 6.1 Authorized Content Scope
Spore is built to exchange and index:
- **Public Domain Audio:** Archival recordings, historic musical works, audiobooks, and historical audio documents whose statutory copyright term has expired or which have been dedicated to the public domain.
- **Permissively Licensed Works (Creative Commons):** Works released under CC0, CC-BY, CC-BY-SA, or open audio licenses.
- **Creator-Distributed Media:** Original productions, sample libraries, modular synthesizer recordings, field recordings, and tracks published directly by artists, bands, or labels seeking sovereign distribution without middleman platforms.
- **Authorized Bootlegs & Field Tapes:** Live performance recordings, community DJ sets, and demos shared in accordance with artist permissions.

### 6.2 Strict Prohibition of Infringing Material
Spore must **not** be used for the unauthorized reproduction, distribution, or acquisition of copyrighted music, commercial discographies, proprietary software, or any materials protected by copyright law without the explicit permission or license from the rights holder.

### 6.3 Decentralized Architecture & User Responsibility
- **No Central Index or Gatekeeper:** Spore does not run any central servers, cloud indexing databases, or hosted file clusters. Content discovery is conducted purely over distributed Freenet state contracts and peer-to-peer announcements.
- **Sovereign User Liability:** Each network participant maintains full autonomy and sole legal responsibility for the directories they index, announce, upload, or download.
- **Developer Stance:** The maintainers, authors, and contributors of Spore do not host, curate, or endorse any user-transferred content and strictly disclaim liability for any unlawful or infringing use of the software.
