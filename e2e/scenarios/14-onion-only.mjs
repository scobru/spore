// B is in onion-only mode, A is on WebRTC only. A WebRTC connection would show B's IP address (ICE candidates carry it,
// through a public contract), so B must not open one: not to download from A, to be downloaded from, or to join by a
// WebRTC invite. B's rtc-node is a local one that isn't there, so the test needs no Tor network.
import assert from "node:assert/strict";
import { freePort } from "../lib/harness.mjs";
import { downloadFrom, joinByInvite, publishCatalog, scanMusic, setup, tab } from "../lib/spore.mjs";

/** Counts the WebRTC connections the page makes, on either backend: Rust's (Tauri's invoke is a fetch to
 * ipc://localhost/<command>) and the webview's own, where it has one. */
const countPeers = (inst) =>
  inst.page.eval(`(() => {
    const fetch = window.fetch.bind(window);
    window.__e2ePeers = 0;
    window.fetch = (url, ...rest) => {
      if (String(url).endsWith("/rtc_new_peer")) window.__e2ePeers++;
      return fetch(url, ...rest);
    };
    if (window.RTCPeerConnection) {
      window.RTCPeerConnection = class extends window.RTCPeerConnection {
        constructor(...args) {
          super(...args);
          window.__e2ePeers++;
        }
      };
    }
  })()`);
const peers = (inst) => inst.page.eval("window.__e2ePeers");

export default {
  description: "onion-only mode never uses WebRTC: no downloads, uploads or radio that would show the IP address",
  freenet: true,
  timeoutMs: 420_000,
  async run(run) {
    const { a, b } = run.instances;
    await setup(run, a, { webrtcOnly: true });
    await setup(run, b, { libp2p: { node: "local", localNodeUrl: `ws://127.0.0.1:${await freePort()}/v3`, onionOnly: true } });
    const aTracks = await scanMusic(a);
    const bTracks = await scanMusic(b);
    await publishCatalog(a);
    await publishCatalog(b);
    await countPeers(a);
    await countPeers(b);

    // B downloads from A: refused on B's side, and B is told why.
    await downloadFrom(b, a.username, aTracks[0]);
    await tab(b, "Transfers");
    await b.ui.waitText("Onion-only mode is on", { timeoutMs: 60_000 });
    b.shot("refused");

    // A downloads from B: A's second connection means its first offer went unanswered for 25 s.
    await downloadFrom(a, b.username, bTracks[0]);
    await a.page.waitFor("window.__e2ePeers >= 2", { timeoutMs: 90_000, what: "A's offer to go unanswered" });

    await joinByInvite(b, Buffer.from(JSON.stringify({ type: "offer", sdp: "v=0" })).toString("base64"), { click: "click" });
    await b.ui.waitText("Onion-only mode is on", { timeoutMs: 10_000 });

    assert.equal(await peers(b), 0, "B made no WebRTC connection");
  },
};
