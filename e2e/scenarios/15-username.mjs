// Peers that never chose a username must not all read "me_sovereign" (it looks like the user's own name): A without
// one shows up in B's Search under a name made from its peer ID, and so does an old client that still sends
// "me_sovereign". A then types a username, and B sees it at its next sync, not at A's next presence refresh (2 min).
import assert from "node:assert/strict";
import { setup, tab } from "../lib/spore.mjs";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const SYNC = "button[title='Fetch peer catalogs from Freenet']";

/** Syncs `inst` until its "Online:" row lists `name`; returns every name in that row. */
async function waitOnline(inst, name, timeoutMs) {
  await tab(inst, "Search");
  for (const end = Date.now() + timeoutMs; ; await sleep(1000)) {
    await inst.ui.click(`css:${SYNC}`);
    await inst.page.waitFor(`!document.querySelector("${SYNC}")?.textContent.includes('Syncing')`, { timeoutMs: 60_000, what: "the sync to finish" });
    const names = await inst.page.eval(`[...document.querySelectorAll("button[title^='Browse '][title$=' shares']")].map((b) => b.textContent.trim())`);
    if (names.includes(name)) return names;
    if (Date.now() > end) throw new Error(`${inst.name} never saw ${name} online (last: ${JSON.stringify(names)})`);
  }
}

export default {
  description: "peers without a username get a name of their own; a new username reaches peers at once",
  freenet: true,
  timeoutMs: 300_000,
  async run(run) {
    const { a, b } = run.instances;
    await setup(run, a, { webrtcOnly: true, username: "me_sovereign" }); // what old versions stored for "no username"
    await setup(run, b, { webrtcOnly: true });
    const unnamed = `user_${(await a.page.eval("localStorage.getItem('spore_p2p_peer_id')")).slice(-6)}`;
    assert.equal(await a.page.eval("document.querySelector('input[aria-label=Username]').value"), unnamed, "A sees its own default name");
    const names = await waitOnline(b, unnamed, 90_000);
    assert.ok(!names.includes("me_sovereign"), `nobody is called me_sovereign (${names})`);

    await a.ui.fill("css:input[aria-label=Username]", "renamed_a");
    const after = await waitOnline(b, "renamed_a", 60_000);
    assert.ok(!after.includes(unnamed), `A's old name is gone (${after})`);
    b.shot("online");

    await tab(a, "Chat");
    await a.ui.waitText("Connected to Freenet", { timeoutMs: 60_000 });
    // push() is private in TypeScript only: it sends a raw delta, here as a client up to 0.7 would.
    await a.page.evalAsync(`window.__sporeE2E.lobby.push({ stations: {}, messages: {
      "old-1": { id: "old-1", peer_id: "peer-oldclient", nick: "me_sovereign", text: "hello from an old client", ts: Date.now() },
    } }).then(() => true)`);
    await tab(b, "Chat");
    await b.ui.waitText("hello from an old client", { timeoutMs: 60_000 });
    const log = await b.page.eval("document.querySelector('[role=log]').textContent");
    assert.ok(log.includes("user_client") && !log.includes("me_sovereign"), `the old client has a name of its own (${log})`);
  },
};
