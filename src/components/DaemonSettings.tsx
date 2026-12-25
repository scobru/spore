import { FC, useEffect, useState } from 'react';
import { Settings, Trash2 } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { DaemonInfo } from '../lib/daemon';
import { Track } from '../types';

/** The Settings tab of a page served by `spore --daemon`: what its config says, and the shared folders. */
export const DaemonSettings: FC<{ daemon: DaemonInfo; onSetShares: (tracks: Track[]) => void }> = ({ daemon, onSetShares }) => {
  // Folders added in the Shares tab since the page loaded aren't in `daemon`.
  const [folders, setFolders] = useState<string[] | null>(null);
  const [error, setError] = useState('');
  const [removing, setRemoving] = useState(false);
  const refresh = () => invoke<DaemonInfo>('daemon_info').then((info) => setFolders(info.folders));
  useEffect(() => {
    refresh().catch((err) => setError(String(err)));
  }, []);

  const remove = async (folderPath: string) => {
    setRemoving(true);
    setError('');
    try {
      onSetShares(await invoke<Track[]>('daemon_remove_folder', { folderPath }));
      await refresh();
    } catch (err) {
      setError(String(err));
    }
    setRemoving(false);
  };

  const rows: [string, string][] = [
    ['Username', daemon.username],
    ['Peer ID', daemon.peerId],
    ['Downloads', daemon.downloadDir],
    ['Freenet node', daemon.freenetUrl],
    ['libp2p', daemon.libp2p ? 'on' : 'off'],
  ];
  const section = 'max-w-xl bg-neutral-900/60 border border-neutral-800 rounded-md p-4 space-y-3 mb-4';
  const heading = 'text-[11px] uppercase tracking-wider text-neutral-400 font-semibold';

  return (
    <div className="flex-1 overflow-auto p-6 font-mono text-xs text-neutral-300">
      <h2 className="flex items-center gap-2 text-sm font-semibold text-neutral-100 mb-6">
        <Settings className="w-4 h-4 text-emerald-400" />
        Settings
      </h2>
      <section className={section}>
        <h3 className={heading}>Shared folders</h3>
        <ul className="space-y-2">
          {folders?.map((folder) => (
            <li key={folder} className="flex items-center justify-between gap-4">
              <span className="break-all">{folder}</span>
              <button
                onClick={() => void remove(folder)}
                disabled={removing}
                title="Stop sharing"
                aria-label={`Stop sharing ${folder}`}
                className="p-1 rounded bg-neutral-800 hover:bg-neutral-700 disabled:opacity-40 cursor-pointer"
              >
                <Trash2 className="w-3 h-3" />
              </button>
            </li>
          ))}
        </ul>
        <p className="text-[11px] text-neutral-500 font-sans">Add one in the Shares tab. Files stay on the server when you stop sharing them.</p>
        {error && <p role="alert" className="text-rose-400">{error}</p>}
      </section>
      <section className={section}>
        <h3 className={heading}>Daemon</h3>
        <dl className="space-y-1">
          {rows.map(([name, value]) => (
            <div key={name} className="flex gap-4">
              <dt className="w-28 shrink-0 text-neutral-500">{name}</dt>
              <dd className="break-all">{value}</dd>
            </div>
          ))}
        </dl>
        <p className="text-[11px] text-neutral-500 font-sans break-all">
          To change these, edit {daemon.configFile} on the server and restart the daemon.
        </p>
      </section>
    </div>
  );
};
