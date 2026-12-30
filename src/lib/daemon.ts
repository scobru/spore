// Spore in a browser, served by `spore --daemon` (src-tauri/src/daemon/web.rs). There's no Tauri here: its internals
// are stood in for by requests to the daemon, so the rest of the app calls `invoke` as ever. The daemon is the peer
// (it shares and downloads whether or not a page is open); this page shows what it does.
import { TransferItem } from '../types';
import { WEBRTC_ONLY_KEY } from './rtc';

export interface DaemonInfo {
  peerId: string;
  username: string;
  folders: string[];
  downloadDir: string;
  freenetUrl: string;
  libp2p: boolean;
  configFile: string;
}

/** Set when this page is a daemon's; null in the desktop app. Set before the app is loaded. */
export let daemon: DaemonInfo | null = null;

type Args = Record<string, unknown> & { onProgress?: { onmessage: (progress: unknown) => void } };

async function call(command: string, args: Args = {}): Promise<unknown> {
  // Asked for when the app loads, and nothing to do: the node is the daemon's.
  if (command === 'rtc_node_stop') return null;
  if (command === 'get_freenet_proxy_ws_url') return `${location.origin.replace(/^http/, 'ws')}/api/freenet`;
  if (command.startsWith('plugin:')) throw `${command} is not available in the daemon`;
  const { onProgress, ...rest } = args;
  const res = await fetch(`/api/invoke/${command}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(rest),
  });
  if (res.status === 401) location.reload(); // the daemon restarted: log in again
  // Rejects with a string, as Tauri's commands do.
  if (!res.ok) throw (await res.text()) || `The daemon answered HTTP ${res.status}`;
  if (command !== 'scan_music_folder') return res.json();

  // A line of JSON per step (web.rs, `scan`).
  const reader = res.body!.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = '';
  for (;;) {
    const { done, value } = await reader.read();
    if (done) throw 'The daemon stopped during the scan';
    const lines = (buffer + value).split('\n');
    buffer = lines.pop()!;
    for (const line of lines) {
      const step = JSON.parse(line) as { progress?: unknown; ok?: unknown; err?: string };
      if (step.ok) return step.ok;
      if (step.err) throw step.err;
      onProgress?.onmessage(step.progress);
    }
  }
}

/** Whether we're logged in; null if no daemon serves this page. */
export async function session(): Promise<boolean | null> {
  const { status } = await fetch('/api/session');
  return status === 204 ? true : status === 401 ? false : null;
}

export async function login(password: string): Promise<boolean> {
  const res = await fetch('/api/login', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ password }),
  });
  if (!res.ok && res.status !== 401) throw new Error(`HTTP ${res.status}`);
  return res.ok;
}

/** Stands in for Tauri; call once logged in, before loading the app. */
export async function connectDaemon(): Promise<void> {
  let nextCallback = 1;
  Object.assign(window, {
    isTauri: true,
    __TAURI_INTERNALS__: {
      invoke: call,
      convertFileSrc: (path: string) => `/api/file?path=${encodeURIComponent(path)}`,
      transformCallback: () => nextCallback++,
      unregisterCallback: () => {},
    },
  });
  const info = (daemon = (await call('daemon_info')) as DaemonInfo);
  // The app keeps these in localStorage; here they are the daemon's.
  const settings = {
    spore_p2p_peer_id: info.peerId,
    spore_username: info.username,
    spore_download_dir: info.downloadDir,
    spore_freenet_ws_url: info.freenetUrl,
    [WEBRTC_ONLY_KEY]: 'true', // radio runs in this page, on the browser's WebRTC
  };
  for (const [key, value] of Object.entries(settings)) localStorage.setItem(key, value);
}

/** Calls `onChange` with the daemon's transfers, now and whenever they change; returns how to stop. */
export function followTransfers(onChange: (transfers: TransferItem[]) => void): () => void {
  const source = new EventSource('/api/transfers');
  source.onmessage = (e) => onChange(JSON.parse(e.data as string) as TransferItem[]);
  return () => source.close();
}
