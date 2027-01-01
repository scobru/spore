// The short web link: A ticks "Short web link" and goes live. Its station reaches the hub (a stand-in for SporeFM) on
// the unlisted path with an invite a browser can play, the link A copies is the hub's short one, and B, pasting that
// link into Listen, hears A. Stopping the broadcast takes the station off the hub.
import http from "node:http";
import { onAir, scanMusic, setup, startBroadcast, tab, waitHears } from "../lib/spore.mjs";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const CORS = { "access-control-allow-origin": "*", "access-control-allow-headers": "content-type" };

export default {
  description: "radio by short web link: unlisted on the hub, heard by B, off the hub when A stops",
  freenet: true,
  relay: true,
  timeoutMs: 300_000,
  async run(run) {
    const { a, b } = run.instances;
    const posts = [];
    const hub = http.createServer((req, res) => {
      if (req.method === "OPTIONS") return res.writeHead(204, CORS).end();
      let body = "";
      req.on("data", (c) => (body += c));
      req.on("end", () => {
        posts.push({ path: req.url, ...JSON.parse(body) });
        res.writeHead(200, CORS).end("{}");
      });
    });
    await new Promise((resolve) => hub.listen(0, "127.0.0.1", resolve));
    const hubUrl = `http://127.0.0.1:${hub.address().port}`;
    const posted = async (what, test, timeoutMs = 60_000) => {
      for (const end = Date.now() + timeoutMs; Date.now() < end; await sleep(500)) {
        const hit = posts.find(test);
        if (hit) return hit;
      }
      throw new Error(`the hub never got ${what} (got: ${JSON.stringify(posts).slice(0, 500)})`);
    };
    try {
      await setup(run, a);
      await setup(run, b);
      await a.configure({ spore_hub_url: hubUrl });
      const tracks = await scanMusic(a);
      await tab(a, "Radio FM", "Broadcast");
      await a.ui.click("Short web link");
      const link = `${hubUrl}/r/${await a.page.eval("localStorage.getItem('spore_radio_room_id')")}`;
      await a.ui.waitText(link);
      await startBroadcast(a);
      await a.ui.waitText("Live on Freenet P2P", { timeoutMs: 90_000 });
      await posted("A's invite", (p) => p.live && p.invite.startsWith("lp2p:"), 90_000);
      if (posts.some((p) => p.live && p.path !== "/api/unlisted")) throw new Error("A's station was sent to the public list");
      a.shot("short-link");

      await tab(b, "Radio FM", "Listen");
      await b.ui.fill("css:#listen-link", link);
      await b.ui.realClick("exact:Listen");
      await waitHears(b, (await onAir(a, tracks)).freq, { timeoutMs: 90_000 });

      await a.ui.realClick("Stop Broadcast");
      await posted("A going off air", (p) => p.live === false);
      const count = posts.length;
      await sleep(3000);
      if (posts.slice(count).some((p) => p.live)) throw new Error("A put its station back on the hub after stopping");
    } finally {
      hub.closeAllConnections();
      hub.close();
    }
  },
};
