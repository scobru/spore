# Spore e2e

Two debug builds of the app, each on a virtual display of its own, a local Freenet testnet and a local rtc-node relay;
scenarios drive the real UI and check outcomes: the tone a radio listener hears, the bytes a download saves, the
message the other side reads. Linux; everything comes from `nix develop .#e2e`.

```sh
nix run .#e2e                                   # build the app if missing, run the suite
nix develop .#e2e -c npm run e2e:build          # rebuild after changes (the frontend is embedded)
nix develop .#e2e -c node e2e/run.mjs --list    # --only a,b · --skip a,b · --keep (leave a failed run up)
```

| scenario | what it checks |
|---|---|
| boot | both instances start, render and get distinct libp2p identities |
| radio-libp2p | B joins A's station by invite code and hears A's track (Opus round trip, right frequency); A counts B |
| chat-lobby | #lobby messages both ways over the Freenet testnet |
| search-download | A publishes its catalog; B finds a track and downloads it over libp2p, byte for byte |
| radio-freenet-link | the #lobby "Live radios" listing, the spore:radio: link, now playing and a track change |
| radio-short-link | A ticks Short web link: its station reaches a stand-in SporeFM hub unlisted, with an invite; B pastes the short link and hears A; stopping takes it off the hub |
| radio-relay-fallback | B listens through the relay; the relay dies; B keeps hearing A directly |
| radio-dj-mic | DJ talkover with the mock microphone: B sees DJ ON MIC, the music ducks and comes back |
| lobby-future-station | a #lobby station dated a year ahead stays out of B's "Live radios" |
| freenet-offline-banner | the node stops: "Freenet is not running" with a working install link and "Check again", also after a restart of the app; the node returns: the banner goes and chat works |
| scan-other-tab | a folder scan goes on while another tab is open: Shares still says Scanning with a progress bar over the files, can't start a second one, then shows the result |
| large-library | A shares over 2000 files: B sees all of them and downloads a folder of 40, queued a few at a time |
| daemon | `spore --daemon` with no display: B finds its tracks and downloads one over WebRTC and one over libp2p; its web API refuses a wrong password and other origins, and downloads B's track onto the daemon's disk |
| local-playback | a track from A's own library comes out of its speakers at the right frequency, and pause silences it; CI also runs it on the AppImage |
| scan-cache | after a restart, scanning the same folder reads only new and changed files, takes the rest from the cache and drops deleted ones |
| onion-only | B in onion-only mode opens no WebRTC connection: downloading from A, being downloaded from, joining by a WebRTC invite; B is told why |
| radio-webrtc-fallback | the listener's rtc-node, then the broadcaster's, doesn't run: B still hears A, over WebRTC |
| username | A without a username, and an old client's `me_sovereign`, show up under a name of their own; A picks one and B sees it at the next sync |

## Not covered

- Onion-only connections over Tor themselves (they need the public Tor network, or a private one in the harness).
- The webview's own WebRTC (Windows, macOS): the harness's WebKit has none, so WebRTC here is always Rust's.
- The daemon's web UI in a browser: the scenario calls its HTTP API as the page does, but doesn't click through it.
- The short link opened in a browser (`/r/<room>` on SporeFM, then `listen/`): the server is in the sporefm repo, and the
  page loads its libp2p SDK from the web. Only its Opus decoder has a check (`npm run test:listen-opus`). It would take a SporeFM checkout, a Chromium and a local copy of the SDK.
- Radio sources other than the playlist: Mic / Line-In, System Audio (the per-instance PulseAudio would make it
  testable), Stream URL (needs a local HTTP stream).

Every new feature adds or extends a scenario ([AGENTS.md](../AGENTS.md)).

Isolation, media mocks, the inspector client and how to write a scenario: [.agents/skills/e2e/SKILL.md](../.agents/skills/e2e/SKILL.md).
CI: `.github/workflows/e2e.yml` (artifacts: logs, page consoles, screenshots).
