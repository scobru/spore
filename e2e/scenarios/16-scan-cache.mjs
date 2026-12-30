// After a restart, scanning the same folder reads only what is new or changed: the rest comes from the scan cache.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { toneWav } from "../lib/fixtures.mjs";
import { scanMusic, setup, tab } from "../lib/spore.mjs";

export default {
  description: "after a restart, a scan reads only new and changed files and drops deleted ones",
  instances: ["a"],
  timeoutMs: 120_000,
  async run(run) {
    const { a } = run.instances;
    await setup(run, a);
    const [same, changed, gone, ...rest] = await scanMusic(a);
    // A marker in the cache shows which files the next scan takes from there.
    const cache = path.join(a.dataDir, "scan-cache.json");
    const known = JSON.parse(fs.readFileSync(cache, "utf8"));
    assert.equal(known.length, 3 + rest.length, "the cache holds every file");
    for (const { track } of known) track.title += " (cached)";
    fs.writeFileSync(cache, JSON.stringify(known));

    await a.restart();
    fs.writeFileSync(path.join(a.music, changed.file), toneWav({ freq: 330, seconds: 1, title: "Changed 330" }));
    fs.writeFileSync(path.join(a.music, "new.wav"), toneWav({ freq: 220, seconds: 1, title: "New 220" }));
    fs.rmSync(path.join(a.music, gone.file));
    await tab(a, "Shares");
    await a.ui.click("Scan Directory");
    await a.ui.waitText(`Scan finished: ${3 + rest.length} audio tracks`, { timeoutMs: 60_000 });
    await a.ui.waitText(`${same.title} (cached)`, { timeoutMs: 10_000 });
    const text = await a.page.eval("document.body.innerText");
    for (const title of ["Changed 330", "New 220"]) assert.ok(text.includes(title), `${title} was read from disk`);
    for (const title of [changed.title, gone.title, "Changed 330 (cached)"]) assert.ok(!text.includes(title), `${title} is gone`);
    a.shot("rescanned");
  },
};
