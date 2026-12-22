// A folder scan goes on while another tab is open: back in Shares it still shows as running, and its result is there
// when it ends. A progress bar counts the files.
import assert from "node:assert/strict";
import { writeMusic } from "../lib/fixtures.mjs";
import { setup, tab } from "../lib/spore.mjs";

export default {
  description: "a folder scan keeps running and reports its result across tab switches",
  instances: ["a"],
  timeoutMs: 120_000,
  async run(run) {
    const { a } = run.instances;
    await setup(run, a);
    const tracks = writeMusic(a.music, "A");
    // The test library scans in no time: hold the scan's answer until the scenario lets it go.
    await a.page.eval(`(() => {
      // Tauri's invoke is a fetch to ipc://localhost/<command>.
      const fetch = window.fetch.bind(window);
      window.__e2eScans = 0;
      const released = new Promise((r) => (window.__e2eReleaseScan = r));
      window.fetch = async (url, ...rest) => {
        if (!String(url).endsWith("/scan_music_folder")) return fetch(url, ...rest);
        window.__e2eScans++;
        const answer = await fetch(url, ...rest);
        await released;
        return answer;
      };
    })()`);
    const scanButton = `[...document.querySelectorAll('button')].find((b) => /^Scan(ning|\\s+Directory)/.test(b.textContent.trim()) && b.getBoundingClientRect().width > 0)`;

    await tab(a, "Shares");
    await a.ui.fill("Local music directory path", a.music);
    await a.ui.click("Scan Directory");
    await a.page.waitFor("window.__e2eScans === 1", { timeoutMs: 10_000, what: "the scan to start" });

    await tab(a, "Search");
    await tab(a, "Shares");
    assert.ok(await a.page.eval(`${scanButton}?.disabled && ${scanButton}.textContent.includes('Scanning')`), "Shares still shows the scan running");
    await a.page.waitFor(`(() => { const p = document.querySelector("[role=progressbar][aria-label='Scan progress']"); return p?.getAttribute('aria-valuenow') === '${tracks.length}' && document.body.innerText.includes('${tracks.length} / ${tracks.length} files'); })()`, { timeoutMs: 10_000, what: "the progress bar to count every file" });
    a.shot("scanning");

    await tab(a, "Transfers");
    await a.page.eval("window.__e2eReleaseScan()");
    await a.page.waitFor(`[...document.querySelectorAll('header nav button')].some((b) => b.textContent.includes('(${tracks.length})'))`, { timeoutMs: 30_000, what: "the scanned tracks to be counted while in Transfers" });
    await tab(a, "Shares");
    await a.ui.waitText(`Scan finished: ${tracks.length} audio tracks`, { timeoutMs: 10_000 });
    await a.ui.waitText(tracks[0].title, { timeoutMs: 10_000 });
    assert.ok(!(await a.page.eval(`!!document.querySelector("[role=progressbar][aria-label='Scan progress']")`)), "the progress bar goes when the scan ends");
    assert.equal(await a.page.eval("window.__e2eScans"), 1, "one scan ran");
    a.shot("finished");
  },
};
