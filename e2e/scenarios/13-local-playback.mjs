// A track from the instance's own library plays: its tone comes out of the speakers, and pause silences it. This is
// also the scenario CI runs on the AppImage, whose playback depends on the GStreamer plugins bundled in it.
import assert from "node:assert/strict";
import { scanMusic, setup } from "../lib/spore.mjs";

export default {
  description: "a track from the own library plays through the speakers and pauses",
  instances: ["a"],
  timeoutMs: 120_000,
  async run(run) {
    const { a } = run.instances;
    await setup(run, a);
    const tracks = await scanMusic(a);
    await a.ui.realClick("Play track locally");
    // The page's web process hangs when WebKit can't build its GStreamer pipeline: then this times out.
    const playing = await a.page.waitFor(
      `(() => { const t = document.querySelector('footer audio'); const titles = ${JSON.stringify(tracks.map((t) => t.title))}; return t.currentTime > 1 ? titles.find((x) => document.querySelector('footer').textContent.includes(x)) : null; })()`,
      { timeoutMs: 30_000, what: "the track to play" }
    );
    const { freq } = tracks.find((t) => t.title === playing);
    const heard = a.speakers();
    run.log(`${playing}: the speakers play ${heard.hz} Hz at rms ${heard.rms.toFixed(3)}`);
    assert.ok(heard.rms > 0.02 && Math.abs(heard.hz - freq) / freq < 0.04, `the speakers play ${freq} Hz (heard ${JSON.stringify(heard)})`);
    a.shot("playing");
    await a.ui.realClick("css:footer button[title=Pause]");
    await a.page.waitFor("document.querySelector('footer audio').paused", { timeoutMs: 10_000, what: "the track to pause" });
    const paused = a.speakers();
    assert.ok(paused.rms < 0.01, `pause silences the speakers (heard ${JSON.stringify(paused)})`);
  },
};
