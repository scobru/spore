import {
  ContractContainer,
  ContractKey,
  ContractType,
  DeltaUpdate,
  FreenetWsApi,
  GetRequest,
  PutRequest,
  SubscribeRequest,
  UpdateData,
  UpdateDataType,
  UpdateRequest,
  WasmContractV1,
} from "@freenetorg/freenet-stdlib";
import { ContractCodeT } from "@freenetorg/freenet-stdlib/common";
import { RelatedContractsT } from "@freenetorg/freenet-stdlib/client-request";
import { blake3 } from "@noble/hashes/blake3.js";
import { invoke } from "@tauri-apps/api/core";
import { createPeerConnection, usingLibp2p, webrtcBlocked } from "./rtc";
import { libp2p } from "./libp2p";
import { currentP2pCodeHash, resolveP2pContract } from "./contractPointer";
import { notFuture } from "./clockSkew";
import p2pWasmUrl from "../wasm/p2p_contract.wasm?url";
import { SearchResult, Track, relPath } from "../types";

export const DEFAULT_FREENET_WS_URL = "ws://127.0.0.1:7509/v1/contract/command";
const DIRECTORY_ROOM_ID = "spore-p2p-directory-v1";
/** libp2p channels carry the opener's Spore peer id in their label (checked against the directory). */
const LIBP2P_CHANNEL_PREFIX = "spore-p2p:";
const LIBP2P_REPUBLISH_MS = 5 * 60_000;
/** We refresh our directory entry's `ts` this often while running, so peers can tell we're online. */
const PRESENCE_MS = 2 * 60_000;
/** Peers whose entry is older than this count as offline: search hides their tracks. Leaves room for
 * Freenet propagation, clock skew and libp2p-mode clients that only republish every 5 minutes. */
const ONLINE_WINDOW_MS = 10 * 60_000;
const REQUEST_TIMEOUT_MS = 25_000;
const CHUNK_SIZE = 32 * 1024; // 32 KB per WebRTC DataChannel message
const MAX_BUFFERED_AMOUNT = 512 * 1024; // 512 KB backpressure cap

/** Tracks per catalog contract: the P2P contract's MAX_TRACKS. */
const CATALOG_PAGE_TRACKS = 2000;
/** Most pages a peer publishes, and we read from a peer. */
const CATALOG_MAX_PAGES = 50;
/** Tracks a peer can publish: a larger library is cut to this. */
export const MAX_PUBLISHED_TRACKS = CATALOG_PAGE_TRACKS * CATALOG_MAX_PAGES;

/** The contract room of one catalog page. The first is the only one Spore up to 0.6.4 knows. */
const catalogRoom = (peerId: string, page: number): string =>
  page === 0 ? `spore-catalog:${peerId}` : `spore-catalog:${peerId}:${page}`;

const RTC_CONFIG: RTCConfiguration = {
  iceServers: [{ urls: "stun:stun.l.google.com:19302" }],
};

const enc = new TextEncoder();
const dec = new TextDecoder();
const asBytes = (b: Uint8Array): number[] => b as unknown as number[];
const toU8 = (s: Uint8Array | number[]): Uint8Array => (s instanceof Uint8Array ? s : new Uint8Array(s));

export interface PeerInfo {
  peer_id: string;
  username: string;
  track_count: number;
  total_bytes: number;
  ts: number;
  /** Where the peer can be reached over libp2p (libp2p mode); absent for WebRTC-only peers. */
  libp2p?: Libp2pInfo;
}

export interface Libp2pInfo {
  libp2p_id: string;
  /** rtc-node's hint (`rtc1.…`), in pieces: the contract caps each entry at MAX_ADDR_LEN. */
  addrs: string[];
}

/** The contract's limits on `addrs`: at most 16 entries of at most 512 characters. */
const LIBP2P_MAX_ADDRS = 16;
const LIBP2P_MAX_ADDR_LEN = 512;
/** Our libp2p info once libp2p mode is up; included whenever we publish our peer entry. */
let ourLibp2p: Libp2pInfo | null = null;

function libp2pEntry(peerId: string, hint: string): Libp2pInfo {
  const pieces = hint.match(new RegExp(`.{1,${LIBP2P_MAX_ADDR_LEN}}`, "g")) ?? [];
  // Too long to publish: peers find us by PeerId alone, just more slowly.
  return { libp2p_id: peerId, addrs: pieces.length <= LIBP2P_MAX_ADDRS ? pieces : [] };
}

/** The hint a directory entry carries, if it's one from rtc-node (older entries list multiaddrs). */
function entryHint(entry: Libp2pInfo): string | undefined {
  const hint = entry.addrs.join("");
  return hint.startsWith("rtc1.") ? hint : undefined;
}

function peerEntry(peerId: string, username: string, shares: Track[], ts: number): PeerInfo {
  const capped = shares.slice(0, MAX_PUBLISHED_TRACKS);
  return {
    peer_id: peerId,
    username,
    track_count: capped.length,
    total_bytes: capped.reduce((acc, t) => acc + t.size_bytes, 0),
    ts,
    ...(ourLibp2p ? { libp2p: ourLibp2p } : {}),
  };
}

export interface CatalogTrack {
  filename: string;
  title: string;
  artist: string;
  album: string;
  genre: string;
  year?: number;
  duration_secs: number;
  bitrate_kbps?: number;
  sample_rate?: number;
  format: string;
  size_bytes: number;
  blake3_hash: string;
}

export interface PeerCatalog {
  peer_id: string;
  username: string;
  ts: number;
  tracks: CatalogTrack[];
}

export interface P2pSignal {
  signal_id: string;
  from_peer: string;
  to_peer: string;
  created_at: number;
  offer?: string;
  answer?: string;
  ts: number;
}

export interface SporeP2pState {
  peers: Record<string, PeerInfo>;
  signals: Record<string, P2pSignal>;
  catalog?: PeerCatalog;
}

// --- Local identity & config helpers ---

export function getOrCreatePeerId(): string {
  const KEY = "spore_p2p_peer_id";
  try {
    const existing = localStorage.getItem(KEY);
    if (existing && /^[a-zA-Z0-9_-]{6,64}$/.test(existing)) return existing;
    const fresh = `peer-${Math.random().toString(36).slice(2, 10)}${Date.now().toString(36).slice(-4)}`;
    localStorage.setItem(KEY, fresh);
    return fresh;
  } catch {
    return `peer-${Math.random().toString(36).slice(2, 10)}`;
  }
}

/** What every peer without a username was called up to 0.7: it says nothing about who that is, so we never show it. */
const LEGACY_DEFAULT_USERNAME = "me_sovereign";

/** The name to show for a peer: its username, or one made from its peer ID if it never chose any. */
export function displayName(peerId: string, username: string | null): string {
  return username && username !== LEGACY_DEFAULT_USERNAME ? username : `user_${peerId.slice(-6)}`;
}

export function getStoredUsername(): string {
  let stored: string | null = null;
  try {
    stored = localStorage.getItem("spore_username");
  } catch {}
  return displayName(getOrCreatePeerId(), stored);
}

export function setStoredUsername(name: string): void {
  try {
    localStorage.setItem("spore_username", name.trim());
  } catch {}
}

export function getStoredFreenetUrl(): string {
  try {
    return localStorage.getItem("spore_freenet_ws_url") || DEFAULT_FREENET_WS_URL;
  } catch {
    return DEFAULT_FREENET_WS_URL;
  }
}

export function setStoredFreenetUrl(url: string): void {
  try {
    localStorage.setItem("spore_freenet_ws_url", url.trim() || DEFAULT_FREENET_WS_URL);
  } catch {}
}

// --- Contract WASM & Key helpers ---

function withTimeout<T>(p: Promise<T>, label = "Freenet request"): Promise<T> {
  return Promise.race([
    p,
    new Promise<never>((_, rej) => setTimeout(() => rej(new Error(`${label} timed out`)), REQUEST_TIMEOUT_MS)),
  ]);
}

const cachedCode = new Map<string, Promise<{ code: Uint8Array; hash: Uint8Array }>>();
function loadContractCode(wasmUrl: string): Promise<{ code: Uint8Array; hash: Uint8Array }> {
  let code = cachedCode.get(wasmUrl);
  if (!code) {
    code = fetch(wasmUrl)
      .then((r) => {
        if (!r.ok) throw new Error(`Failed to load contract ${wasmUrl}: HTTP ${r.status}`);
        return r.arrayBuffer();
      })
      .then((buf) => {
        const code = new Uint8Array(buf);
        return { code, hash: blake3(code) };
      });
    cachedCode.set(wasmUrl, code);
  }
  return code;
}

export function p2pContractKey(roomId: string) {
  return contractKey(p2pWasmUrl, roomId);
}

/** `code` is null when the network uses a newer contract build than the one bundled here. */
async function contractKey(wasmUrl: string, roomId: string): Promise<{
  key: ContractKey;
  code: Uint8Array | null;
  params: Uint8Array;
}> {
  const bundled = await loadContractCode(wasmUrl);
  // The P2P contract's current build comes from its signed pointer (contractPointer.ts).
  const hash = wasmUrl === p2pWasmUrl ? await currentP2pCodeHash(bundled.hash) : bundled.hash;
  const code = hash.every((b, i) => b === bundled.hash[i]) ? bundled.code : null;
  const params = enc.encode(roomId);
  const combined = new Uint8Array(hash.length + params.length);
  combined.set(hash, 0);
  combined.set(params, hash.length);
  const key = new ContractKey(blake3(combined), hash);
  return { key, code, params };
}

function emptyState(): SporeP2pState {
  return { peers: {}, signals: {} };
}

function parseStateBytes(raw?: number[] | Uint8Array | null): SporeP2pState | null {
  if (!raw || raw.length === 0) return null;
  try {
    const parsed = JSON.parse(dec.decode(toU8(raw))) as Partial<SporeP2pState>;
    const now = Date.now();
    const keep = <T>(m: Record<string, T> | undefined, ok: (v: T) => boolean) =>
      Object.fromEntries(Object.entries(m || {}).filter(([, v]) => ok(v)));
    return {
      peers: keep(parsed.peers, (p) => notFuture(p.ts, now)),
      signals: keep(parsed.signals, (sig) => notFuture(sig.ts, now) && notFuture(sig.created_at, now)),
      catalog: parsed.catalog && notFuture(parsed.catalog.ts, now) ? parsed.catalog : undefined,
    };
  } catch {
    return null;
  }
}

type UpdateNotificationLike = {
  key: ContractKey;
  update?: { updateDataType?: number; updateData?: { state?: number[]; delta?: number[] } | null };
};

export async function resolveFreenetWsUrl(wsUrl: string): Promise<string> {
  if (!wsUrl.startsWith("ws://")) return wsUrl;
  try {
    return await invoke<string>("get_freenet_proxy_ws_url", { targetUrl: wsUrl });
  } catch {
    return wsUrl;
  }
}

async function openFreenetSocket(
  wsUrl: string,
  onNotify?: (n: UpdateNotificationLike) => void,
  onDrop?: (err: Error) => void
): Promise<FreenetWsApi> {
  const effectiveUrl = await resolveFreenetWsUrl(wsUrl);
  return withTimeout(
    new Promise<FreenetWsApi>((resolve, reject) => {
      let opened = false;
      const api = new FreenetWsApi(
        new URL(effectiveUrl),
        {
          onContractPut: () => {},
          onContractGet: () => {},
          onContractUpdate: () => {},
          onContractUpdateNotification: (n) => onNotify?.(n as unknown as UpdateNotificationLike),
          onContractNotFound: () => {},
          onDelegateResponse: () => {},
          onErr: (e) => {
            const msg = e?.cause ? String(e.cause) : JSON.stringify(e);
            if (!opened) reject(new Error(`Freenet error: ${msg}`));
          },
          onOpen: () => {
            opened = true;
            // Settle which P2P contract build is current before anyone derives a key over this socket.
            void loadContractCode(p2pWasmUrl).then(
              ({ hash }) => {
                resolveP2pContract(api, hash);
                resolve(api);
              },
              (err) => reject(err)
            );
          },
          onClose: () => {
            const err = new Error(`Freenet node connection closed (${wsUrl})`);
            if (!opened) reject(err);
            else onDrop?.(err);
          },
        },
        ""
      );
    }),
    "Freenet node connection"
  );
}

function closeApi(api: FreenetWsApi | null) {
  if (!api) return;
  try {
    (api as unknown as { ws?: WebSocket }).ws?.close();
  } catch {}
}

async function getRaw(api: FreenetWsApi, key: ContractKey): Promise<Uint8Array | number[] | null> {
  try {
    const res = await withTimeout(api.get(new GetRequest(key, false, false, false)), "Freenet get");
    const raw = (res as { state?: Uint8Array | number[] })?.state;
    return raw && raw.length > 0 ? raw : null;
  } catch {
    return null;
  }
}

async function getOrNull(api: FreenetWsApi, key: ContractKey): Promise<SporeP2pState | null> {
  return parseStateBytes(await getRaw(api, key));
}

async function putOrUpdate(
  api: FreenetWsApi,
  roomId: string,
  deltaState: Partial<SporeP2pState>
): Promise<void> {
  const fullPayload: SporeP2pState = {
    peers: deltaState.peers || {},
    signals: deltaState.signals || {},
    ...(deltaState.catalog ? { catalog: deltaState.catalog } : {}),
  };
  await putOrUpdateBytes(api, p2pWasmUrl, roomId, enc.encode(JSON.stringify(fullPayload)));
}

/** Puts the contract with `bytes` as its state if it doesn't exist yet, else applies them as a delta. */
async function putOrUpdateBytes(api: FreenetWsApi, wasmUrl: string, roomId: string, bytes: Uint8Array): Promise<void> {
  const { key, code, params } = await contractKey(wasmUrl, roomId);
  const existing = await getRaw(api, key);
  if (!existing) {
    if (!code) {
      throw new Error("The network has moved to a newer version of spore's P2P contract; please update spore");
    }
    const contract = new WasmContractV1(
      new ContractCodeT(asBytes(code), asBytes(key.codePart() ?? new Uint8Array())),
      asBytes(params),
      key
    );
    const container = new ContractContainer(ContractType.WasmContractV1, contract);
    await withTimeout(
      api.put(new PutRequest(container, asBytes(bytes), new RelatedContractsT(), false)),
      "Freenet put"
    );
  } else {
    const update = new UpdateData(UpdateDataType.DeltaUpdate, new DeltaUpdate(asBytes(bytes)));
    await withTimeout(api.update(new UpdateRequest(key, update)), "Freenet update");
  }
}

// --- Public Catalog & Discovery API ---

export async function publishCatalogToFreenet(
  peerId: string,
  username: string,
  shares: Track[],
  wsUrl = getStoredFreenetUrl()
): Promise<{ publishedTracks: number }> {
  const api = await openFreenetSocket(wsUrl);
  try {
    const ts = Date.now();
    const capped = shares.slice(0, MAX_PUBLISHED_TRACKS);
    const catalogTracks: CatalogTrack[] = capped.map((t) => ({
      filename: relPath(t),
      title: t.title,
      artist: t.artist,
      album: t.album,
      genre: t.genre,
      ...(t.year !== undefined ? { year: t.year } : {}),
      duration_secs: t.duration_secs,
      ...(t.bitrate_kbps !== undefined ? { bitrate_kbps: t.bitrate_kbps } : {}),
      ...(t.sample_rate !== undefined ? { sample_rate: t.sample_rate } : {}),
      format: t.format,
      size_bytes: t.size_bytes,
      blake3_hash: t.blake3_hash,
    }));

    // Last page first: if one fails, the first page still has its old `ts`, and readers keep the old catalog.
    for (let page = Math.max(Math.ceil(catalogTracks.length / CATALOG_PAGE_TRACKS), 1) - 1; page >= 0; page--) {
      const tracks = catalogTracks.slice(page * CATALOG_PAGE_TRACKS, (page + 1) * CATALOG_PAGE_TRACKS);
      await putOrUpdate(api, catalogRoom(peerId, page), { catalog: { peer_id: peerId, username, ts, tracks } });
    }

    await putOrUpdate(api, DIRECTORY_ROOM_ID, { peers: { [peerId]: peerEntry(peerId, username, shares, ts) } });

    return { publishedTracks: catalogTracks.length };
  } finally {
    closeApi(api);
  }
}

/** A peer's whole catalog: its pages up to the first that isn't full. */
async function fetchCatalog(api: FreenetWsApi, peerId: string): Promise<CatalogTrack[]> {
  const tracks: CatalogTrack[] = [];
  let ts = 0;
  for (let page = 0; page < CATALOG_MAX_PAGES; page++) {
    const { key } = await p2pContractKey(catalogRoom(peerId, page));
    const catalog = (await getOrNull(api, key))?.catalog;
    // A page older than the first is left from when the library was larger.
    if (!catalog || catalog.ts < ts) break;
    if (page === 0) ts = catalog.ts;
    for (const track of catalog.tracks) tracks.push(track);
    if (catalog.tracks.length < CATALOG_PAGE_TRACKS) break;
  }
  return tracks;
}

export async function fetchNetworkCatalogs(
  myPeerId: string,
  wsUrl = getStoredFreenetUrl()
): Promise<{ peers: PeerInfo[]; results: SearchResult[] }> {
  const api = await openFreenetSocket(wsUrl);
  try {
    const { key: dirKey } = await p2pContractKey(DIRECTORY_ROOM_ID);
    const dirState = (await getOrNull(api, dirKey)) || emptyState();
    const now = Date.now();
    const peers = Object.values(dirState.peers)
      .filter((p) => p.peer_id === myPeerId || now - p.ts < ONLINE_WINDOW_MS)
      .sort((a, b) => b.ts - a.ts)
      .map((p) => ({ ...p, username: displayName(p.peer_id, p.username) }));

    const results: SearchResult[] = [];
    for (const peer of peers) {
      if (peer.peer_id === myPeerId) continue;
      const tracks = await fetchCatalog(api, peer.peer_id);
      tracks.forEach((ct, i) => {
        const cut = ct.filename.lastIndexOf('/');
        results.push({
          id: `net-${peer.peer_id}-${ct.blake3_hash || i}`,
          peerUser: peer.username,
          peerId: peer.peer_id,
          freeSlots: 4,
          queueLength: 0,
          speedKbps: 5000,
          track: {
            ...ct,
            folder: ct.filename.slice(0, Math.max(cut, 0)),
            filename: ct.filename.slice(cut + 1),
            path: "",
          },
        });
      });
    }

    return { peers, results };
  } finally {
    closeApi(api);
  }
}

// --- Binary framing over WebRTC DataChannel ---
// Header: 64 bytes transferId (UTF-8, null-padded) + 8 bytes Float64LE offset = 72 bytes.

const HEADER_BYTES = 72;

function encodeChunkFrame(transferId: string, offset: number, chunk: Uint8Array): ArrayBuffer {
  const frame = new Uint8Array(HEADER_BYTES + chunk.byteLength);
  const idBytes = enc.encode(transferId);
  frame.set(idBytes.subarray(0, 64), 0);
  const view = new DataView(frame.buffer);
  view.setFloat64(64, offset, true);
  frame.set(chunk, HEADER_BYTES);
  return frame.buffer;
}

function decodeChunkFrame(buf: ArrayBuffer): { transferId: string; offset: number; chunk: Uint8Array } {
  const bytes = new Uint8Array(buf);
  let idEnd = 64;
  for (let i = 0; i < 64; i++) {
    if (bytes[i] === 0) {
      idEnd = i;
      break;
    }
  }
  const transferId = dec.decode(bytes.subarray(0, idEnd));
  const view = new DataView(buf);
  const offset = view.getFloat64(64, true);
  const chunk = bytes.subarray(HEADER_BYTES);
  return { transferId, offset, chunk };
}

function encodeSignal(desc: RTCSessionDescriptionInit): string {
  return btoa(unescape(encodeURIComponent(JSON.stringify(desc))));
}

function decodeSignal(code: string): RTCSessionDescriptionInit {
  return JSON.parse(decodeURIComponent(escape(atob(code.trim()))));
}

function waitIceGatheringComplete(pc: RTCPeerConnection): Promise<void> {
  if (pc.iceGatheringState === "complete") return Promise.resolve();
  return new Promise((resolve) => {
    const done = () => {
      pc.removeEventListener("icegatheringstatechange", check);
      clearTimeout(timer);
      resolve();
    };
    const check = () => pc.iceGatheringState === "complete" && done();
    pc.addEventListener("icegatheringstatechange", check);
    const timer = setTimeout(done, 4000);
  });
}

// --- P2P Node for Seeding & Downloading ---

export interface DownloadCallbacks {
  onProgress: (transferredBytes: number, speedBps: number, etaSecs: number) => void;
  onComplete: (localPath: string) => void;
  /** A failed attempt will be retried after `delayMs`. */
  onRetry: (attempt: number, maxRetries: number, delayMs: number, err: string) => void;
  /** Final failure: retries are exhausted or the error can't be fixed by retrying. */
  onError: (err: string) => void;
}

export const MAX_DOWNLOAD_RETRIES = 3;
/** Downloads running at once from one peer; the rest wait, so a folder of thousands doesn't start all together. */
export const MAX_DOWNLOADS_PER_PEER = 3;
const retryDelayMs = (attempt: number) => 2000 * 2 ** (attempt - 1); // 2s, 4s, 8s

/** What a peer says about a transfer: a JSON text message. */
interface ControlMessage {
  type: string;
  transferId?: string;
  blake3_hash?: string;
  offset?: number;
  error?: string;
  /** In `request_file`: the receiver sends a `file_result` when it's done. Spore up to 0.7.4 doesn't. */
  confirms?: boolean;
  /** In `file_error`: asking again can't help. */
  fatal?: boolean;
}

/** Both sides show this one. */
const FILE_CHANGED = "The file changed since it was shared: its owner has to scan the folder and publish the catalog again";

export interface UploadEventCallbacks {
  onUploadStart: (transferId: string, peerUser: string, peerId: string, track: Track) => void;
  onUploadProgress: (transferId: string, transferredBytes: number, speedBps: number, etaSecs: number) => void;
  onUploadComplete: (transferId: string) => void;
  onUploadError: (transferId: string, err: string) => void;
}

interface ActiveDownload {
  transferId: string;
  targetPeerId: string;
  track: Track;
  /** Has one of its peer's download slots; false while it waits for one. */
  started: boolean;
  attempt: number;
  retryTimer?: ReturnType<typeof setTimeout>;
  destDir: string;
  receivedBytes: number;
  lastTickTime: number;
  lastTickBytes: number;
  /** What we have can't be trusted: the next attempt starts from zero. */
  restart: boolean;
  /** Settles when every chunk received so far is on disk. */
  writing: Promise<void>;
  paused: boolean;
  cancelled: boolean;
  callbacks: DownloadCallbacks;
}

export class FreenetP2pNode {
  private api: FreenetWsApi | null = null;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private stopped = false;
  private myPeerId = "";
  private wsUrl = DEFAULT_FREENET_WS_URL;
  private getShares: () => Track[] = () => [];
  private uploadCallbacks: UploadEventCallbacks | null = null;

  /** `pc` is the RTCPeerConnection, or for libp2p channels just something that closes the channel. */
  private peerChannels = new Map<string, { pc: { close(): void }; dc: RTCDataChannel }>();
  private libp2pTimer: ReturnType<typeof setInterval> | null = null;
  private presenceTimer: ReturnType<typeof setInterval> | null = null;
  /** Latest directory state, for looking up peers' libp2p info. */
  private directory: SporeP2pState | null = null;
  private handledIncomingSignals = new Set<string>();
  private pendingOutgoingSignals = new Map<
    string,
    {
      pc: RTCPeerConnection;
      dc: RTCDataChannel;
      resolve: (dc: RTCDataChannel) => void;
      reject: (err: Error) => void;
    }
  >();
  private activeDownloads = new Map<string, ActiveDownload>();
  /** Uploads being sent or waiting for the peer's result. One taken out, or replaced by a new request, stops. */
  private uploads = new Map<string, { peer: string; dc: RTCDataChannel }>();

  async start(
    myPeerId: string,
    wsUrl: string,
    getShares: () => Track[],
    uploadCallbacks: UploadEventCallbacks
  ): Promise<void> {
    this.stop();
    this.stopped = false;
    this.myPeerId = myPeerId;
    this.wsUrl = wsUrl;
    this.getShares = getShares;
    this.uploadCallbacks = uploadCallbacks;

    const api = await openFreenetSocket(
      wsUrl,
      (n) => {
        const u = n.update;
        const raw = u?.updateDataType === 2 ? u.updateData?.delta : u?.updateData?.state;
        const st = parseStateBytes(raw);
        if (st) void this.handleDirectoryState(st);
      },
      () => {}
    );
    if (this.stopped) {
      closeApi(api);
      return;
    }
    this.api = api;

    const { key } = await p2pContractKey(DIRECTORY_ROOM_ID);
    const existing = await getOrNull(api, key);
    if (existing) {
      await this.handleDirectoryState(existing);
    }
    try {
      await api.subscribe(new SubscribeRequest(key, undefined));
    } catch {}

    this.pollTimer = setInterval(() => {
      if (!this.api || this.stopped) return;
      void getOrNull(this.api, key).then((st) => {
        if (st) void this.handleDirectoryState(st);
      });
    }, 3000);

    this.announce();
    this.presenceTimer = setInterval(() => this.announce(), PRESENCE_MS);

    if (usingLibp2p()) void this.startLibp2p();
  }

  /** Publishes our directory entry: our current username, share count and last-seen time. */
  announce(): void {
    if (!this.api || this.stopped) return;
    const entry = peerEntry(this.myPeerId, getStoredUsername(), this.getShares(), Date.now());
    void putOrUpdate(this.api, DIRECTORY_ROOM_ID, { peers: { [this.myPeerId]: entry } }).catch((err) =>
      console.warn("[Spore P2P] announcing presence failed:", err)
    );
  }

  /** libp2p mode: accept channels from peers, and publish where we can be reached. */
  private async startLibp2p(): Promise<void> {
    libp2p.onChannel = (dc, libp2pPeer, label) => {
      if (!label.startsWith(LIBP2P_CHANNEL_PREFIX)) {
        dc.close();
        return;
      }
      const sporePeerId = label.slice(LIBP2P_CHANNEL_PREFIX.length);
      // Wire it now so no message is lost, then drop it if the directory says that Spore peer
      // has a different libp2p identity (the label is only a claim).
      this.wireDataChannel(sporePeerId, { close: () => dc.close() }, dc);
      void this.libp2pInfoOf(sporePeerId).then((info) => {
        if (info && info.libp2p_id !== libp2pPeer) {
          console.warn(`[Spore P2P] libp2p peer ${libp2pPeer} claimed to be ${sporePeerId}; closing`);
          dc.close();
        }
      });
    };
    try {
      const info = await libp2p.start();
      const publish = async () => {
        ourLibp2p = libp2pEntry(info.peerId, await libp2p.hint);
        if (!this.api || this.stopped) return;
        const entry = peerEntry(this.myPeerId, getStoredUsername(), this.getShares(), Date.now());
        void putOrUpdate(this.api, DIRECTORY_ROOM_ID, { peers: { [this.myPeerId]: entry } }).catch((err) =>
          console.warn("[Spore P2P] publishing our libp2p addresses failed:", err)
        );
      };
      await publish();
      this.libp2pTimer = setInterval(() => void publish(), LIBP2P_REPUBLISH_MS);
    } catch (err) {
      console.warn("[Spore P2P] libp2p mode failed to start:", err);
    }
  }

  stop(): void {
    this.stopped = true;
    if (this.pollTimer) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
    if (this.libp2pTimer) {
      clearInterval(this.libp2pTimer);
      this.libp2pTimer = null;
    }
    if (this.presenceTimer) {
      clearInterval(this.presenceTimer);
      this.presenceTimer = null;
    }
    libp2p.onChannel = null; // the node itself keeps running (radio may use it)
    for (const { pc, dc } of this.peerChannels.values()) {
      try {
        dc.close();
        pc.close();
      } catch {}
    }
    this.peerChannels.clear();
    for (const pending of this.pendingOutgoingSignals.values()) {
      pending.reject(new Error("P2P node stopped"));
      try {
        pending.pc.close();
      } catch {}
    }
    this.pendingOutgoingSignals.clear();
    closeApi(this.api);
    this.api = null;
  }

  private async handleDirectoryState(state: SporeP2pState): Promise<void> {
    if (this.stopped || !this.api) return;
    this.directory = state;

    for (const [sigId, sig] of Object.entries(state.signals)) {
      // 1. Incoming offer for us
      if (sig.to_peer === this.myPeerId && sig.offer && !sig.answer && !this.handledIncomingSignals.has(sigId)) {
        this.handledIncomingSignals.add(sigId);
        void this.acceptOffer(sigId, sig);
      }

      // 2. Answer to our outgoing offer
      if (sig.from_peer === this.myPeerId && sig.answer) {
        const pending = this.pendingOutgoingSignals.get(sigId);
        if (pending) {
          this.pendingOutgoingSignals.delete(sigId);
          void this.completeOutgoingOffer(sig.to_peer, pending, sig.answer);
        }
      }
    }
  }

  private async acceptOffer(sigId: string, sig: P2pSignal): Promise<void> {
    if (!this.api || !sig.offer || webrtcBlocked()) return;
    const pc = createPeerConnection(RTC_CONFIG);

    pc.ondatachannel = (ev) => {
      const dc = ev.channel;
      this.wireDataChannel(sig.from_peer, pc, dc);
    };

    try {
      await pc.setRemoteDescription(decodeSignal(sig.offer));
      const answer = await pc.createAnswer();
      await pc.setLocalDescription(answer);
      await waitIceGatheringComplete(pc);

      const encodedAnswer = encodeSignal(pc.localDescription!);
      await putOrUpdate(this.api, DIRECTORY_ROOM_ID, {
        signals: {
          [sigId]: {
            ...sig,
            answer: encodedAnswer,
            ts: Date.now(),
          },
        },
      });
    } catch (err) {
      console.warn("[Spore P2P] Failed to accept offer:", err);
      pc.close();
    }
  }

  private async completeOutgoingOffer(
    remotePeerId: string,
    pending: {
      pc: RTCPeerConnection;
      dc: RTCDataChannel;
      resolve: (dc: RTCDataChannel) => void;
      reject: (err: Error) => void;
    },
    encodedAnswer: string
  ): Promise<void> {
    try {
      await pending.pc.setRemoteDescription(decodeSignal(encodedAnswer));
      if (pending.dc.readyState === "open") {
        this.wireDataChannel(remotePeerId, pending.pc, pending.dc);
        pending.resolve(pending.dc);
      } else {
        pending.dc.addEventListener(
          "open",
          () => {
            this.wireDataChannel(remotePeerId, pending.pc, pending.dc);
            pending.resolve(pending.dc);
          },
          { once: true }
        );
      }
    } catch (err) {
      pending.reject(err instanceof Error ? err : new Error(String(err)));
    }
  }

  private wireDataChannel(remotePeerId: string, pc: { close(): void }, dc: RTCDataChannel) {
    dc.binaryType = "arraybuffer";
    this.peerChannels.set(remotePeerId, { pc, dc });

    const gone = () => {
      for (const [id, upload] of this.uploads) {
        if (upload.dc === dc) this.failUpload(id, "Peer connection closed before the download finished");
      }
      const cur = this.peerChannels.get(remotePeerId);
      if (cur?.dc !== dc) return;
      this.peerChannels.delete(remotePeerId);
      // Without this, a peer dropping mid-transfer leaves its downloads "transferring" forever.
      for (const dl of this.activeDownloads.values()) {
        if (dl.started && dl.targetPeerId === remotePeerId) this.failDownload(dl.transferId, "Peer connection closed");
      }
    };
    dc.onclose = gone;
    // A message that didn't go out leaves a hole in what the peer gets: the channel is no use any more.
    dc.onerror = () => {
      dc.close();
      gone();
    };

    // A chunk's promise is returned: over libp2p the peer sends the next ones only as these are
    // written, instead of as fast as the network takes them (they'd pile up in memory).
    dc.onmessage = (ev) => {
      if (typeof ev.data === "string") {
        try {
          const msg = JSON.parse(ev.data) as ControlMessage;
          void this.handleControlMessage(remotePeerId, dc, msg);
        } catch {}
      } else if (ev.data instanceof ArrayBuffer) {
        return this.handleBinaryChunk(ev.data);
      }
    };
  }

  private async handleControlMessage(
    remotePeerId: string,
    dc: RTCDataChannel,
    msg: ControlMessage
  ) {
    if (msg.type === "request_file" && msg.transferId && msg.blake3_hash) {
      const track = this.getShares().find((t) => t.blake3_hash === msg.blake3_hash);
      if (!track || !track.path) {
        dc.send(JSON.stringify({ type: "file_error", transferId: msg.transferId, error: "Track not found on peer" }));
        return;
      }
      void this.streamFileToPeer(dc, msg.transferId, remotePeerId, track, msg.offset || 0, !!msg.confirms);
    } else if ((msg.type === "cancel_file" || msg.type === "file_result") && msg.transferId) {
      if (this.uploads.get(msg.transferId)?.peer !== remotePeerId) return;
      if (msg.type === "cancel_file") {
        this.failUpload(msg.transferId, "Cancelled by the peer");
      } else if (msg.error) {
        this.failUpload(msg.transferId, `The peer couldn't save it: ${msg.error}`);
      } else {
        this.uploads.delete(msg.transferId);
        this.uploadCallbacks?.onUploadComplete(msg.transferId);
      }
    } else if (msg.type === "file_done" && msg.transferId) {
      const dl = this.activeDownloads.get(msg.transferId);
      // With a retry pending, this is the end of the attempt that failed.
      if (!dl || dl.cancelled || dl.retryTimer) return;
      // The last chunks may still be on their way to disk: hashed without them, the file is "corrupt".
      await dl.writing;
      if (dl.cancelled || dl.retryTimer || this.activeDownloads.get(msg.transferId) !== dl) return;
      try {
        const finalPath = await invoke<string>("finalize_download", {
          destDir: dl.destDir,
          filename: relPath(dl.track),
          expectedBlake3: dl.track.blake3_hash,
        });
        this.sendControl(dc, { type: "file_result", transferId: msg.transferId });
        this.endDownload(dl);
        dl.callbacks.onComplete(finalPath);
      } catch (err) {
        // Hash mismatch or missing .part: the partial data can't be trusted, start over.
        const error = err instanceof Error ? err.message : String(err);
        this.sendControl(dc, { type: "file_result", transferId: msg.transferId, error });
        this.failDownload(msg.transferId, error, { restartFromZero: true });
      }
    } else if (msg.type === "file_error" && msg.transferId) {
      const error = msg.error || "Remote peer failed to send file";
      this.failDownload(msg.transferId, error, { fatal: msg.fatal || error === "Track not found on peer" });
    }
  }

  /** Sends if the channel still takes it; if not, its closing tells the peer. */
  private sendControl(dc: RTCDataChannel | undefined, msg: ControlMessage): void {
    try {
      dc?.send(JSON.stringify(msg));
    } catch {}
  }

  private failUpload(transferId: string, err: string): void {
    if (this.uploads.delete(transferId)) this.uploadCallbacks?.onUploadError(transferId, err);
  }

  private async streamFileToPeer(
    dc: RTCDataChannel,
    transferId: string,
    remotePeerId: string,
    track: Track,
    startOffset: number,
    confirms: boolean
  ) {
    const upload = { peer: remotePeerId, dc };
    this.uploads.set(transferId, upload);
    const running = () => !this.stopped && this.uploads.get(transferId) === upload;
    this.uploadCallbacks?.onUploadStart(transferId, remotePeerId, remotePeerId, track);

    let offset = startOffset;
    const total = track.size_bytes;
    let lastTick = performance.now();
    let lastBytes = offset;

    try {
      // Edited since the scan (tags, say), it can't match the hash the peer checks: don't send it all for nothing.
      if ((await invoke<string>("compute_file_hash", { filePath: track.path })) !== track.blake3_hash) {
        if (!running()) return;
        this.sendControl(dc, { type: "file_error", transferId, error: FILE_CHANGED, fatal: true });
        this.failUpload(transferId, FILE_CHANGED);
        return;
      }

      while (offset < total) {
        if (!running()) return;

        if (dc.bufferedAmount > MAX_BUFFERED_AMOUNT) {
          await new Promise((r) => setTimeout(r, 20));
          continue;
        }

        const chunkU8 = new Uint8Array(
          await invoke<ArrayBuffer>("read_file_chunk", { filePath: track.path, offset, length: CHUNK_SIZE })
        );
        if (!running()) return;
        if (chunkU8.byteLength === 0) break;

        dc.send(encodeChunkFrame(transferId, offset, chunkU8));
        offset += chunkU8.byteLength;

        const now = performance.now();
        if (now - lastTick >= 350 || offset >= total) {
          const dt = Math.max((now - lastTick) / 1000, 0.05);
          const speedBps = (offset - lastBytes) / dt;
          const etaSecs = speedBps > 0 ? Math.ceil((total - offset) / speedBps) : 0;
          this.uploadCallbacks?.onUploadProgress(transferId, offset, speedBps, etaSecs);
          lastTick = now;
          lastBytes = offset;
        }
      }

      if (!running()) return;
      dc.send(JSON.stringify({ type: "file_done", transferId, blake3_hash: track.blake3_hash }));
      // Sent isn't saved: it's complete when the peer says so (`file_result`). Older ones never do.
      if (!confirms) {
        this.uploads.delete(transferId);
        this.uploadCallbacks?.onUploadComplete(transferId);
      }
    } catch (err) {
      if (!running()) return;
      const msg = err instanceof Error ? err.message : String(err);
      this.sendControl(dc, { type: "file_error", transferId, error: msg });
      this.failUpload(transferId, msg);
    }
  }

  /** Writes a chunk after the ones before it; the promise settles when it's on disk. */
  private handleBinaryChunk(buf: ArrayBuffer): Promise<void> | undefined {
    const { transferId, offset, chunk } = decodeChunkFrame(buf);
    const dl = this.activeDownloads.get(transferId);
    if (!dl || dl.cancelled) return;
    return (dl.writing = dl.writing.then(() => this.writeChunk(dl, offset, chunk)));
  }

  private async writeChunk(dl: ActiveDownload, offset: number, chunk: Uint8Array) {
    const { transferId } = dl;
    // Chunks still coming from an attempt that failed, or past one that's missing: writing them would hide the hole.
    if (dl.cancelled || dl.retryTimer || this.activeDownloads.get(transferId) !== dl || offset > dl.receivedBytes) return;
    try {
      // Raw bytes, `u32 BE head length | JSON head | chunk`: as an argument the chunk would go as
      // a JSON array of numbers, several times its size and slow to build and parse.
      const head = new TextEncoder().encode(JSON.stringify({ destDir: dl.destDir, filename: relPath(dl.track), offset }));
      const body = new Uint8Array(4 + head.byteLength + chunk.byteLength);
      new DataView(body.buffer).setUint32(0, head.byteLength);
      body.set(head, 4);
      body.set(chunk, 4 + head.byteLength);
      await invoke("write_file_chunk", body);

      dl.receivedBytes = Math.max(dl.receivedBytes, offset + chunk.byteLength);
      const now = performance.now();
      if (now - dl.lastTickTime >= 300 || dl.receivedBytes >= dl.track.size_bytes) {
        const dt = Math.max((now - dl.lastTickTime) / 1000, 0.05);
        const speedBps = (dl.receivedBytes - dl.lastTickBytes) / dt;
        const remaining = Math.max(0, dl.track.size_bytes - dl.receivedBytes);
        const etaSecs = speedBps > 0 ? Math.ceil(remaining / speedBps) : 0;
        dl.callbacks.onProgress(dl.receivedBytes, speedBps, etaSecs);
        dl.lastTickTime = now;
        dl.lastTickBytes = dl.receivedBytes;
      }
    } catch (err) {
      const error = err instanceof Error ? err.message : String(err);
      const dc = this.peerChannels.get(dl.targetPeerId)?.dc;
      this.sendControl(dc, { type: "file_result", transferId, error });
      this.sendControl(dc, { type: "cancel_file", transferId }); // stops older peers, which don't know file_result
      this.failDownload(transferId, error);
    }
  }

  /** A peer's libp2p info from the directory (refetched if we haven't seen the peer yet). */
  private async libp2pInfoOf(sporePeerId: string): Promise<Libp2pInfo | null> {
    if (!this.directory?.peers[sporePeerId] && this.api) {
      const { key } = await p2pContractKey(DIRECTORY_ROOM_ID);
      this.directory = (await getOrNull(this.api, key)) ?? this.directory;
    }
    return this.directory?.peers[sporePeerId]?.libp2p ?? null;
  }

  private async getOrConnectChannel(targetPeerId: string): Promise<RTCDataChannel> {
    const existing = this.peerChannels.get(targetPeerId);
    if (existing && existing.dc.readyState === "open") {
      return existing.dc;
    }

    if (!this.api) {
      await this.start(this.myPeerId, this.wsUrl, this.getShares, this.uploadCallbacks!);
    }
    if (!this.api) {
      throw new Error("Freenet node not connected");
    }

    if (usingLibp2p()) {
      const entry = await this.libp2pInfoOf(targetPeerId);
      if (entry) {
        try {
          const dc = await libp2p.connect(entry.libp2p_id, entryHint(entry), LIBP2P_CHANNEL_PREFIX + this.myPeerId);
          this.wireDataChannel(targetPeerId, { close: () => dc.close() }, dc);
          return dc;
        } catch (err) {
          console.warn(`[Spore P2P] libp2p connection to ${targetPeerId} failed; ${webrtcBlocked() ? "WebRTC is off (onion-only)" : "trying WebRTC"}:`, err);
        }
      }
    }

    const pc = createPeerConnection(RTC_CONFIG);
    const dc = pc.createDataChannel("spore-p2p", { ordered: true });
    dc.binaryType = "arraybuffer";

    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    await waitIceGatheringComplete(pc);

    const sigId = `${this.myPeerId}__${targetPeerId}__${Date.now()}`;
    const encodedOffer = encodeSignal(pc.localDescription!);

    return new Promise<RTCDataChannel>((resolve, reject) => {
      const timeout = setTimeout(() => {
        this.pendingOutgoingSignals.delete(sigId);
        try {
          pc.close();
        } catch {}
        reject(new Error("Peer did not answer P2P handshake in time"));
      }, 25_000);

      this.pendingOutgoingSignals.set(sigId, {
        pc,
        dc,
        resolve: (openDc) => {
          clearTimeout(timeout);
          resolve(openDc);
        },
        reject: (err) => {
          clearTimeout(timeout);
          reject(err);
        },
      });

      void putOrUpdate(this.api!, DIRECTORY_ROOM_ID, {
        signals: {
          [sigId]: {
            signal_id: sigId,
            from_peer: this.myPeerId,
            to_peer: targetPeerId,
            created_at: Date.now(),
            offer: encodedOffer,
            ts: Date.now(),
          },
        },
      }).catch((err) => {
        clearTimeout(timeout);
        this.pendingOutgoingSignals.delete(sigId);
        pc.close();
        reject(err instanceof Error ? err : new Error(String(err)));
      });
    });
  }

  /**
   * Starts (or, with `resumeFrom`, resumes) a download once its peer has a free slot. Failed attempts are retried automatically,
   * resuming from the bytes already written to the .part file.
   */
  async startDownload(
    transferId: string,
    targetPeerId: string,
    track: Track,
    destDir: string,
    callbacks: DownloadCallbacks,
    resumeFrom = 0
  ): Promise<void> {
    const dl: ActiveDownload = {
      transferId,
      targetPeerId,
      track,
      started: false,
      attempt: 0,
      destDir,
      receivedBytes: resumeFrom,
      lastTickTime: performance.now(),
      lastTickBytes: resumeFrom,
      restart: false,
      writing: Promise.resolve(),
      paused: false,
      cancelled: false,
      callbacks,
    };
    this.activeDownloads.set(transferId, dl);
    await this.startWaiting(targetPeerId);
  }

  /** Requests the peer's waiting downloads, oldest first, while it has free slots. */
  private async startWaiting(peerId: string): Promise<void> {
    const waiting: ActiveDownload[] = [];
    let free = MAX_DOWNLOADS_PER_PEER;
    for (const dl of this.activeDownloads.values()) {
      if (dl.targetPeerId !== peerId) continue;
      if (dl.started) free--;
      else waiting.push(dl);
      if (free <= 0) return;
    }
    await Promise.all(
      waiting.slice(0, free).map((dl) => {
        dl.started = true;
        return this.requestFile(dl);
      })
    );
  }

  /** The download is over (done, failed or cancelled): its slot goes to the next one. */
  private endDownload(dl: ActiveDownload): void {
    clearTimeout(dl.retryTimer);
    this.activeDownloads.delete(dl.transferId);
    void this.startWaiting(dl.targetPeerId);
  }

  private async requestFile(dl: ActiveDownload): Promise<void> {
    try {
      const dc = await this.getOrConnectChannel(dl.targetPeerId);
      if (dl.cancelled || this.activeDownloads.get(dl.transferId) !== dl) return;
      dc.send(
        JSON.stringify({
          type: "request_file",
          transferId: dl.transferId,
          blake3_hash: dl.track.blake3_hash,
          offset: dl.receivedBytes,
          confirms: true,
        })
      );
    } catch (err) {
      this.failDownload(dl.transferId, err instanceof Error ? err.message : String(err));
    }
  }

  /** Schedules a retry with backoff, or reports the final failure. */
  private failDownload(
    transferId: string,
    err: string,
    opts: { fatal?: boolean; restartFromZero?: boolean } = {}
  ): void {
    const dl = this.activeDownloads.get(transferId);
    if (dl && opts.restartFromZero) dl.restart = true;
    // A retry is already pending (e.g. channel close right after a chunk error): one failure, one retry.
    if (!dl || dl.cancelled || dl.retryTimer) return;

    if (opts.fatal || dl.attempt >= MAX_DOWNLOAD_RETRIES) {
      this.endDownload(dl);
      dl.callbacks.onError(dl.attempt > 0 ? `${err} (after ${dl.attempt} retries)` : err);
      return;
    }

    dl.attempt += 1;
    const delayMs = retryDelayMs(dl.attempt);
    dl.callbacks.onRetry(dl.attempt, MAX_DOWNLOAD_RETRIES, delayMs, err);
    dl.retryTimer = setTimeout(async () => {
      if (dl.restart) {
        dl.restart = false;
        dl.receivedBytes = 0;
        dl.lastTickBytes = 0;
        try {
          await invoke("cancel_download_part", { destDir: dl.destDir, filename: relPath(dl.track) });
        } catch (e) {
          console.error("[Spore P2P] Could not remove bad .part file before retry:", e);
        }
      }
      dl.retryTimer = undefined;
      if (dl.cancelled) return;
      dl.lastTickTime = performance.now();
      void this.requestFile(dl);
    }, delayMs);
  }

  cancelDownload(transferId: string, targetPeerId?: string, destDir?: string, filename?: string): void {
    const dl = this.activeDownloads.get(transferId);
    if (dl) {
      dl.cancelled = true;
      clearTimeout(dl.retryTimer);
      this.endDownload(dl);
    }
    if (targetPeerId) {
      const ch = this.peerChannels.get(targetPeerId);
      if (ch && ch.dc.readyState === "open") {
        try {
          ch.dc.send(JSON.stringify({ type: "cancel_file", transferId }));
        } catch {}
      }
    }
    if (destDir && filename) {
      // After the in-flight write, or it could recreate the .part we just removed.
      void (dl?.writing ?? Promise.resolve())
        .then(() => invoke("cancel_download_part", { destDir, filename }))
        .catch(() => {});
    }
  }
}
