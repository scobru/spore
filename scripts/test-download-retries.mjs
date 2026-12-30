// Exercises FreenetP2pNode download retries with a stubbed peer channel and Tauri backend.
// Run: npm run test:retries
import assert from 'node:assert/strict';
import { blake3 } from '@noble/hashes/blake3.js';
import { createServer } from 'vite';

// Backoff delays → 0 so the test runs instantly.
const realSetTimeout = globalThis.setTimeout;

const invokes = [];
let invokeImpl = async () => undefined;
// The app's modules read localStorage at import time. WebRTC only: there's no rtc-node here.
const store = new Map([['spore_webrtc_only', 'true']]);
globalThis.localStorage = { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) };
globalThis.window = { __TAURI_INTERNALS__: { invoke: (cmd, args) => { invokes.push(cmd); return invokeImpl(cmd, args); } } };

const vite = await createServer({ server: { middlewareMode: true }, appType: 'custom', logLevel: 'error' });
const { FreenetP2pNode, MAX_DOWNLOAD_RETRIES, MAX_DOWNLOADS_PER_PEER } = await vite.ssrLoadModule('/src/lib/freenetP2p.ts');
// Only now (Vite itself relies on real timers while loading modules).
globalThis.setTimeout = (fn, _ms, ...a) => realSetTimeout(fn, 0, ...a);
const tick = () => new Promise((r) => realSetTimeout(r, 20));
// Wait for async retries to settle instead of guessing a fixed delay.
const until = async (cond) => {
  for (let i = 0; i < 300 && !cond(); i++) await new Promise((r) => realSetTimeout(r, 10));
};
const track = { filename: 'a.flac', blake3_hash: 'abc', size_bytes: 1000 };

function setup({ connectFailures = 0 } = {}) {
  const node = new FreenetP2pNode();
  const sent = [];
  let connects = 0;
  node.getOrConnectChannel = async () => {
    if (connects++ < connectFailures) throw new Error('handshake timeout');
    return { send: (s) => sent.push(JSON.parse(s)) };
  };
  const events = { retries: [], errors: [], completed: [] };
  const callbacks = {
    onProgress: () => {},
    onComplete: (p) => events.completed.push(p),
    onRetry: (attempt, max, delay, err) => events.retries.push({ attempt, max, err }),
    onError: (e) => events.errors.push(e),
  };
  return { node, sent, events, callbacks };
}

// 1. Transient connect failures are retried, then the request goes out.
{
  const { node, sent, events, callbacks } = setup({ connectFailures: 2 });
  await node.startDownload('t1', 'peer', track, '/dl', callbacks);
  await until(() => sent.length === 1);
  assert.deepEqual(events.retries.map((r) => r.attempt), [1, 2]);
  assert.equal(events.errors.length, 0);
  assert.equal(sent.length, 1);
  assert.equal(sent[0].offset, 0);
}

// 2. Persistent failure: MAX retries, then one final error.
{
  const { node, events, callbacks } = setup({ connectFailures: 99 });
  await node.startDownload('t2', 'peer', track, '/dl', callbacks);
  await until(() => events.errors.length === 1);
  assert.equal(events.retries.length, MAX_DOWNLOAD_RETRIES);
  assert.equal(events.errors.length, 1);
  assert.match(events.errors[0], /after 3 retries/);
}

// 3. Peer drops mid-transfer: retry resumes from the received byte count.
{
  const { node, sent, events, callbacks } = setup();
  await node.startDownload('t3', 'peer', track, '/dl', callbacks);
  node.activeDownloads.get('t3').receivedBytes = 400;
  node.failDownload('t3', 'Peer connection closed');
  node.failDownload('t3', 'duplicate failure'); // e.g. chunk error + close: must not double-retry
  await until(() => sent.length === 2);
  await tick(); // give a (wrong) second retry the chance to show up
  assert.equal(events.retries.length, 1);
  assert.deepEqual(sent.map((m) => m.offset), [0, 400]);
}

// 4. Track gone from peer: no retry.
{
  const { node, events, callbacks } = setup();
  await node.startDownload('t4', 'peer', track, '/dl', callbacks);
  await node.handleControlMessage('peer', null, { type: 'file_error', transferId: 't4', error: 'Track not found on peer' });
  assert.equal(events.retries.length, 0);
  assert.deepEqual(events.errors, ['Track not found on peer']);
}

// 5. Hash mismatch on finalize: .part is removed and the retry starts from 0.
{
  const { node, sent, events, callbacks } = setup();
  await node.startDownload('t5', 'peer', track, '/dl', callbacks);
  node.activeDownloads.get('t5').receivedBytes = 1000;
  invokes.length = 0;
  invokeImpl = async (cmd) => { if (cmd === 'finalize_download') throw 'BLAKE3 mismatch'; };
  await node.handleControlMessage('peer', null, { type: 'file_done', transferId: 't5' });
  await until(() => sent.length === 2);
  invokeImpl = async () => undefined;
  assert.equal(events.retries.length, 1);
  assert.ok(invokes.includes('cancel_download_part'));
  assert.deepEqual(sent.map((m) => m.offset), [0, 0]);
}

// 6. Cancel while a retry is pending: nothing more is requested.
{
  const { node, sent, events, callbacks } = setup();
  await node.startDownload('t6', 'peer', track, '/dl', callbacks);
  globalThis.setTimeout = (fn, _ms, ...a) => realSetTimeout(fn, 50, ...a); // keep the retry pending
  node.failDownload('t6', 'Peer connection closed');
  node.cancelDownload('t6');
  await new Promise((r) => realSetTimeout(r, 100));
  globalThis.setTimeout = (fn, _ms, ...a) => realSetTimeout(fn, 0, ...a);
  assert.equal(sent.length, 1);
  assert.equal(events.errors.length, 0);
}

// 7. Manual retry after failure resumes from the given offset.
{
  const { node, sent, callbacks } = setup();
  await node.startDownload('t7', 'peer', track, '/dl', callbacks, 650);
  assert.equal(sent[0].offset, 650);
}

// 8. Cancel while a chunk write is in flight: the .part is removed only after that write, so it can't come back.
{
  const { node, callbacks } = setup();
  await node.startDownload('t8', 'peer', track, '/dl', callbacks);
  const log = [];
  invokeImpl = async (cmd) => {
    if (cmd === 'write_file_chunk') await new Promise((r) => realSetTimeout(r, 30));
    log.push(cmd);
  };
  const frame = new ArrayBuffer(72 + 100);
  new Uint8Array(frame).set(new TextEncoder().encode('t8'));
  const written = node.handleBinaryChunk(frame);
  await new Promise((r) => realSetTimeout(r, 5)); // the write is now on its way to disk
  node.cancelDownload('t8', undefined, '/dl', 'a.flac');
  await written;
  await until(() => log.length === 2);
  invokeImpl = async () => undefined;
  assert.deepEqual(log, ['write_file_chunk', 'cancel_download_part']);
}

// 9. A whole folder: only a few downloads per peer run at once, the rest wait their turn; other peers aren't held up.
{
  const { node, sent, events, callbacks } = setup();
  const ids = Array.from({ length: 10 }, (_, i) => `q${i}`);
  await Promise.all(ids.map((id) => node.startDownload(id, 'peer', track, '/dl', callbacks)));
  const asked = () => sent.map((m) => m.transferId);
  assert.deepEqual(asked(), ids.slice(0, MAX_DOWNLOADS_PER_PEER));
  await node.startDownload('other', 'peer2', track, '/dl', callbacks);
  assert.equal(asked().at(-1), 'other');

  // A cancelled waiting download takes no slot; a cancelled, failed or finished running one frees its own.
  node.cancelDownload(ids[3]);
  await tick();
  assert.equal(sent.length, MAX_DOWNLOADS_PER_PEER + 1);
  node.cancelDownload(ids[0]);
  node.failDownload(ids[1], 'gone', { fatal: true });
  await node.handleControlMessage('peer', null, { type: 'file_done', transferId: ids[2] });
  await until(() => sent.length === MAX_DOWNLOADS_PER_PEER + 4);
  assert.deepEqual(asked().slice(-3), ids.slice(4, 7));

  // The peer going away is a failure of the downloads it was sending, not of those still waiting.
  const dc = {};
  node.wireDataChannel('peer', { close() {} }, dc);
  events.retries.length = 0;
  dc.onclose();
  assert.equal(events.retries.length, MAX_DOWNLOADS_PER_PEER);
}

// 10. Two nodes, one sending to the other: the sender's upload is complete only if the receiver has the file.
{
  const { RustDataChannel } = await vite.ssrLoadModule('/src/lib/rtc.ts');
  const hash = (bytes) => Buffer.from(blake3(bytes)).toString('hex');
  const original = new Uint8Array(500_000).map((_, i) => (i * 7) % 251);
  const shared = { filename: 'a.flac', path: '/m/a.flac', size_bytes: original.length, blake3_hash: hash(original) };

  /** `failWrite(n)`: whether the receiver's nth write fails. `sends`: messages the sender gets out. `old`: the receiver doesn't confirm. */
  async function transfer({ onDisk = original, failWrite = () => false, sends = Infinity, old = false } = {}) {
    let part = new Uint8Array();
    let writes = 0;
    invokeImpl = async (cmd, a) => {
      if (cmd === 'compute_file_hash') return hash(onDisk);
      if (cmd === 'read_file_chunk') return onDisk.slice(a.offset, a.offset + a.length).buffer;
      if (cmd === 'cancel_download_part') part = new Uint8Array();
      if (cmd === 'write_file_chunk') {
        if (failWrite(++writes)) throw 'Access is denied';
        const head = 4 + new DataView(a.buffer).getUint32(0);
        const { offset } = JSON.parse(new TextDecoder().decode(a.slice(4, head)));
        const grown = new Uint8Array(Math.max(part.length, offset + a.length - head));
        grown.set(part);
        grown.set(a.slice(head), offset);
        part = grown;
      }
      if (cmd === 'finalize_download') {
        if (hash(part) !== a.expectedBlake3) throw 'BLAKE3 mismatch';
        return '/dl/a.flac';
      }
    };
    const channels = [];
    const channel = (to, limit) => {
      let sent = 0;
      const dc = new RustDataChannel('test', {
        send: async (_id, bytes, isText) => {
          if (++sent > limit) throw new Error('gone');
          let text = isText && new TextDecoder().decode(bytes);
          if (text && old) text = text.replace(',"confirms":true', '');
          if (old && text && text.includes('file_result')) return;
          const data = isText ? text : bytes.slice().buffer;
          realSetTimeout(() => channels[to].deliver(data), 1);
        },
        close: async () => channels.forEach((c) => c.setState('closed')),
      });
      dc.bind(1);
      dc.setState('open');
      return dc;
    };
    channels.push(channel(1, sends), channel(0, Infinity));
    const sender = new FreenetP2pNode();
    const { node: receiver, events, callbacks } = setup({ connectFailures: 99 });
    const connect = receiver.getOrConnectChannel;
    receiver.getOrConnectChannel = async () => (channels[1].readyState === 'open' ? channels[1] : connect());
    sender.getShares = () => [shared];
    const uploads = [];
    sender.uploadCallbacks = {
      onUploadStart: () => uploads.push('started'),
      onUploadProgress: () => {},
      // What the receiver had by then.
      onUploadComplete: () => uploads.push(events.completed.length ? 'saved' : 'not saved'),
      onUploadError: (_id, e) => uploads.push(e),
    };
    sender.wireDataChannel('receiver', { close() {} }, channels[0]);
    receiver.wireDataChannel('sender', { close() {} }, channels[1]);
    const realError = console.error;
    if (sends < Infinity) console.error = () => {}; // the send that fails says so
    await receiver.startDownload('pair', 'sender', shared, '/dl', callbacks);
    await until(() => events.completed.length || events.errors.length);
    await tick();
    console.error = realError;
    invokeImpl = async () => undefined;
    assert.equal(sender.uploads.size, 0);
    return { uploads, ...events };
  }

  const fine = await transfer();
  assert.deepEqual(fine.uploads, ['started', 'saved']);
  assert.equal(fine.retries.length, 0);

  // Edited after the scan: nothing is sent, and asking again is pointless.
  const edited = await transfer({ onDisk: original.map((b, i) => (i === 100 ? b ^ 1 : b)) });
  assert.equal(edited.retries.length, 0);
  assert.match(edited.errors[0], /changed since it was shared/);
  assert.match(edited.uploads.at(-1), /changed since it was shared/);

  // The receiver can't write: the sender hears why, every time.
  const full = await transfer({ failWrite: () => true });
  assert.equal(full.errors.length, 1);
  assert.deepEqual(full.uploads.filter((u) => u !== 'started'), Array(MAX_DOWNLOAD_RETRIES + 1).fill("The peer couldn't save it: Access is denied"));

  // One write fails: one retry, from the last good byte, is enough.
  const once = await transfer({ failWrite: (n) => n === 5 });
  assert.deepEqual([once.retries.length, once.completed.length, once.uploads.at(-1)], [1, 1, 'saved']);

  // The connection goes while sending: neither side waits forever.
  const cut = await transfer({ sends: 5 });
  assert.equal(cut.errors.length, 1);
  assert.deepEqual(cut.uploads, ['started', 'Peer connection closed before the download finished']);

  // Spore up to 0.7.4 doesn't confirm: sent is all there is to know.
  const older = await transfer({ old: true });
  assert.equal(older.completed.length, 1);
  assert.equal(older.uploads.length, 2);
}

console.log('all retry checks passed');
await vite.close();
