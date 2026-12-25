import React from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import { DaemonLogin } from "./components/DaemonLogin";
import { connectDaemon, session } from "./lib/daemon";
import "./App.css";

const root = ReactDOM.createRoot(document.getElementById("root") as HTMLElement);

// Loaded once there's a backend: Tauri's, or the daemon's after a login.
async function start() {
  const { default: App } = await import("./App");
  root.render(
    <React.StrictMode>
      <App />
    </React.StrictMode>,
  );
}

async function startInBrowser() {
  const loggedIn = await session().catch(() => null);
  if (loggedIn === null) return start(); // the dev server, without a backend
  const enter = () => connectDaemon().then(start);
  if (loggedIn) return enter();
  root.render(<DaemonLogin onLogin={() => void enter()} />);
}

const inTauri = "__TAURI_INTERNALS__" in window;
void (inTauri ? start() : startInBrowser());

// The e2e harness (e2e/, debug builds with SPORE_E2E=1): a handle on what the UI doesn't show, such as the radio
// player's audio context, for scenarios to check what a listener hears.
if (inTauri) void invoke<boolean>("e2e_mode")
  .then(async (on) => {
    if (!on) return;
    const { libp2p } = await import("./lib/libp2p");
    const { lobby } = await import("./lib/freenetLobby");
    (window as unknown as { __sporeE2E: unknown }).__sporeE2E = { libp2p, lobby };
  })
  .catch(() => {});
