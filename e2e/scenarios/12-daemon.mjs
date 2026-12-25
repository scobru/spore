// `spore --daemon` on a machine without a display: it shares its folder with nobody logged in, B (the app) finds a
// track and downloads it, once over WebRTC and once over libp2p. Then the web UI's HTTP API, called as the page calls it:
// the login, and a download of B's track onto the daemon's disk.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { writeMusic } from "../lib/fixtures.mjs";
import { appBinary, childEnv, freePort, waitPort } from "../lib/harness.mjs";
import { scanMusic, setup, tab } from "../lib/spore.mjs";
import { rtcNodeBinary } from "../lib/tools.mjs";

const PASSWORD = "e2e password";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sha256 = (file) => createHash("sha256").update(fs.readFileSync(file)).digest("hex");
const findFile = (dir, name) => fs.readdirSync(dir, { recursive: true }).map(String).find((f) => path.basename(f) === name);

async function until(what, ms, check) {
  const end = Date.now() + ms;
  for (;;) {
    const got = await check();
    if (got) return got;
    if (Date.now() > end) throw new Error(`${what} didn't happen within ${ms} ms`);
    await sleep(1000);
  }
}

async function startDaemon(run) {
  const base = path.join(run.dir, "daemon");
  const music = path.join(base, "music");
  fs.mkdirSync(base, { recursive: true });
  const tracks = writeMusic(music, "DAEMON", { seconds: 10 });
  const port = await freePort();
  fs.writeFileSync(
    path.join(base, "daemon.toml"),
    `username = "e2e_daemon"\nfolders = ["music"]\ndata_dir = "data"\nfreenet_url = "${run.freenet.wsUrl}"\nlibp2p = true\nrelays = ["${run.relay.addr}"]\nweb_password = "${PASSWORD}"\nweb_listen = "127.0.0.1:${port}"\n`
  );
  // As in the harness: nothing that phones home or finds the LAN's real nodes.
  fs.mkdirSync(path.join(base, "data", "libp2p"), { recursive: true });
  fs.writeFileSync(path.join(base, "data", "libp2p", "config.json"), JSON.stringify({ probe: false, report: false, "crash-reports": false, nodetrust: false, upnp: false, mdns: false }));
  const out = fs.openSync(path.join(base, "daemon.log"), "a");
  // childEnv drops DISPLAY and WAYLAND_DISPLAY: a daemon that needs one fails here.
  const env = childEnv(process.env, { HOME: base, SPORE_RTC_NODE: await rtcNodeBinary(run.log) });
  const child = spawn(appBinary(), ["--daemon", "--config", path.join(base, "daemon.toml")], { env, stdio: ["ignore", out, out] });
  const stop = () => new Promise((resolve) => (child.exitCode !== null || child.signalCode ? resolve() : (child.once("exit", resolve), child.kill("SIGTERM"))));
  await waitPort(port, 30_000, "the daemon's web UI").catch(async (e) => (await stop(), Promise.reject(e)));
  return { tracks, stop, url: `http://127.0.0.1:${port}`, downloads: path.join(base, "data", "downloads"), log: () => fs.readFileSync(path.join(base, "daemon.log"), "utf8") };
}

/** B syncs until it lists `track` from the daemon, downloads it, and has the daemon's bytes. */
async function download(b, track) {
  await tab(b, "Search");
  const row = `[...document.querySelectorAll('tbody tr')].find((r) => r.textContent.includes(${JSON.stringify(track.title)}) && r.textContent.includes('@e2e_daemon'))`;
  await until(`B finding "${track.title}"`, 90_000, async () => {
    await b.ui.click("css:button[title='Fetch peer catalogs from Freenet']");
    await b.page.waitFor("!document.querySelector(\"button[title='Fetch peer catalogs from Freenet']\")?.textContent.includes('Syncing')", { timeoutMs: 60_000, what: "the sync to finish" });
    await b.ui.fill("Search artist, track", track.title);
    return b.page.eval(`!!${row}`);
  });
  await b.page.eval(`${row}.querySelector("button[title='Download track']").click()`);
  const saved = await until(`B saving "${track.title}"`, 120_000, () => findFile(b.downloads, path.basename(track.path)));
  assert.equal(sha256(path.join(b.downloads, saved)), track.sha256, "B's copy is the daemon's file");
}

/** The web UI's side of it, as the page does it (src/lib/daemon.ts), with the cookie a browser would keep. */
async function logIn(url) {
  const post = (where, body, headers = {}) => fetch(url + where, { method: "POST", headers: { "content-type": "application/json", ...headers }, body: JSON.stringify(body) });
  assert.equal((await post("/api/invoke/load_library", {})).status, 401, "nothing without a login");
  assert.equal((await post("/api/login", { password: "wrong password" })).status, 401);
  const res = await post("/api/login", { password: PASSWORD });
  assert.equal(res.status, 204);
  const cookie = res.headers.get("set-cookie").split(";")[0];
  assert.equal((await post("/api/invoke/load_library", {}, { cookie, origin: "http://127.0.0.1:1" })).status, 401, "another site's page can't use the session");
  return async (command, args = {}) => {
    const r = await post(`/api/invoke/${command}`, args, { cookie });
    if (!r.ok) throw new Error(`${command}: HTTP ${r.status} ${await r.text()}`);
    return r.json();
  };
}

export default {
  description: "spore --daemon shares without a display over WebRTC and libp2p, and downloads for its web UI",
  freenet: true,
  relay: true,
  instances: ["b"],
  timeoutMs: 420_000,
  async run(run) {
    const { b } = run.instances;
    const daemon = await startDaemon(run);
    try {
      await until("the daemon publishing its catalog", 60_000, () => daemon.log().includes("catalog published"));
      await until("the daemon's libp2p", 60_000, () => daemon.log().includes("libp2p up"));

      await setup(run, b, { backend: "rust" });
      await download(b, daemon.tracks[0]);
      await setup(run, b, { backend: "libp2p" });
      await download(b, daemon.tracks[1]);
      assert.ok(!b.consoleHas(/libp2p connection to .* failed; trying WebRTC/), "the second download went over libp2p");

      const page = await (await fetch(daemon.url)).text();
      assert.match(page, /<div id="root"/, "the web UI is Spore's frontend");

      const invoke = await logIn(daemon.url);
      assert.equal((await invoke("load_library")).length, daemon.tracks.length);
      const [wanted] = await scanMusic(b);
      await b.ui.click("Publish Catalog on Freenet");
      await b.ui.waitText("Catalog published on Freenet", { timeoutMs: 90_000 });
      const { path: _, ...track } = (await b.page.evalAsync("window.__TAURI_INTERNALS__.invoke('load_library')")).find((t) => t.title === wanted.title);
      const peerId = await b.page.eval("localStorage.getItem('spore_p2p_peer_id')");
      await invoke("daemon_download", { id: "dl-e2e", peerId, peerUser: b.username, track: { ...track, path: "" } });
      const saved = await until("the daemon's download", 120_000, () => fs.existsSync(daemon.downloads) && findFile(daemon.downloads, path.basename(wanted.path)));
      assert.equal(sha256(path.join(daemon.downloads, saved)), wanted.sha256, "the daemon's copy is B's file");
    } finally {
      await daemon.stop();
    }
  },
};
