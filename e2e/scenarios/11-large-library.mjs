// A shares more files than one catalog contract holds (2000): B sees every one of them, and downloads a whole folder,
// a few files at a time.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { setup, tab } from "../lib/spore.mjs";

const BULK = 2050;
const FOLDER = 40;

export default {
  description: "a library of over 2000 files is published whole, and a folder of it downloads in a queue",
  freenet: true,
  relay: true,
  timeoutMs: 300_000,
  async run(run) {
    const { a, b } = run.instances;
    await setup(run, a);
    await setup(run, b);
    // Release notes are shared like audio, and cost nothing to write.
    const write = (folder, n) => {
      fs.mkdirSync(path.join(a.music, folder), { recursive: true });
      for (let i = 0; i < n; i++) fs.writeFileSync(path.join(a.music, folder, `${folder} ${i}.txt`), `${folder} ${i}\n`);
    };
    write("Bulk", BULK);
    write("Wanted", FOLDER);
    const total = BULK + FOLDER;
    await tab(a, "Shares");
    await a.ui.fill("Local music directory path", a.music);
    await a.ui.click("Scan Directory");
    await a.ui.waitText(`Scan finished: ${total} audio tracks`, { timeoutMs: 60_000 });
    await a.ui.click("Publish Catalog on Freenet");
    await a.ui.waitText(`Catalog published on Freenet (${total} tracks)`, { timeoutMs: 90_000 });

    await tab(b, "Search");
    const row = `[...document.querySelectorAll('tbody tr')].find((r) => r.textContent.includes('@${a.username}'))`;
    const end = Date.now() + 90_000;
    for (;;) {
      await b.ui.click("css:button[title='Fetch peer catalogs from Freenet']");
      await b.page.waitFor("!document.querySelector(\"button[title='Fetch peer catalogs from Freenet']\")?.textContent.includes('Syncing')", { timeoutMs: 60_000, what: "the sync to finish" });
      await b.ui.fill("Search artist, track", "Wanted");
      if (await b.page.eval(`!!${row}`)) break;
      if (Date.now() > end) throw new Error(`B never found @${a.username}'s files`);
      await new Promise((r) => setTimeout(r, 3000));
    }
    await b.page.eval(`${row}.querySelector("button[title='Browse user shared folders']").click()`);
    await b.ui.waitText(`${total} tracks available`, { timeoutMs: 10_000 });
    b.shot("browse");

    // Only the rows in view exist: the wanted folder is the last one.
    await b.page.eval("(() => { const s = document.querySelector('dialog .overflow-auto'); s.scrollTop = s.scrollHeight; })()");
    const button = `document.querySelector("dialog button[aria-label='Download folder Wanted']")`;
    await b.page.waitFor(`(() => { const s = document.querySelector('dialog .overflow-auto'); if (${button}) return true; s.scrollTop -= 200; return false; })()`, { timeoutMs: 20_000, what: "the folder's download button" });
    await b.page.eval(`${button}.click()`);

    const saved = () => fs.readdirSync(b.downloads, { recursive: true }).map(String).filter((f) => f.endsWith(".txt"));
    const deadline = Date.now() + 120_000;
    while (saved().length < FOLDER && Date.now() < deadline) await new Promise((r) => setTimeout(r, 500));
    b.shot("transfers");
    assert.equal(saved().length, FOLDER, "B saved the whole folder");
    for (let i = 0; i < FOLDER; i++) {
      assert.equal(fs.readFileSync(path.join(b.downloads, "Wanted", `Wanted ${i}.txt`), "utf8"), `Wanted ${i}\n`);
    }
  },
};
