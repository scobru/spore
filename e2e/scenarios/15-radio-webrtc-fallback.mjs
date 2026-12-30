// libp2p comes first, but radio still plays when one side's rtc-node doesn't run: first the listener's, which asks the
// station for WebRTC after libp2p failed; then the broadcaster's, which offers WebRTC by itself. The broken node is a
// local one that isn't there.
import assert from "node:assert/strict";
import { freePort } from "../lib/harness.mjs";
import { hearsWebRtc, listenByLink, onAir, scanMusic, setup, startBroadcast, waitHears, watchAudio } from "../lib/spore.mjs";

export default {
  description: "radio falls back to WebRTC when the listener's or the broadcaster's libp2p doesn't work",
  freenet: true,
  relay: true,
  timeoutMs: 420_000,
  async run(run) {
    const { a, b } = run.instances;
    const broken = { libp2p: { node: "local", localNodeUrl: `ws://127.0.0.1:${await freePort()}/v3` } };
    const tuneIn = async (tracks) => {
      await startBroadcast(a);
      await a.ui.waitText("Live on Freenet P2P", { timeoutMs: 90_000 });
      await watchAudio(b);
      await listenByLink(b, a);
      const playing = await onAir(a, tracks);
      await waitHears(b, playing.freq, { timeoutMs: 120_000, probe: hearsWebRtc });
      assert.equal(await b.page.eval("window.__sporeE2E.libp2p.player"), null, "B hears it over WebRTC");
      await a.ui.waitText("👥 1", { timeoutMs: 30_000 });
    };

    await setup(run, a);
    await setup(run, b, broken);
    const tracks = await scanMusic(a);
    await tuneIn(tracks);
    b.shot("listener-fallback");

    await setup(run, a, broken);
    await setup(run, b);
    await tuneIn(await scanMusic(a));
    b.shot("broadcaster-fallback");
  },
};
