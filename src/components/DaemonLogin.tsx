import { FC, FormEvent, useState } from 'react';
import { login } from '../lib/daemon';

/** Asks for the daemon's `web_password` before the app loads. */
export const DaemonLogin: FC<{ onLogin: () => void }> = ({ onLogin }) => {
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError('');
    try {
      if (await login(password)) return onLogin();
      setError("That's not the password.");
    } catch (err) {
      setError(`Can't reach the daemon: ${err instanceof Error ? err.message : String(err)}`);
    }
    setBusy(false);
  };

  return (
    <main className="h-screen w-screen bg-neutral-950 text-neutral-100 flex items-center justify-center font-mono text-xs">
      <form onSubmit={(e) => void submit(e)} className="w-72 space-y-3 bg-neutral-900/60 border border-neutral-800 rounded-md p-6">
        <h1 className="flex items-center gap-2 font-extrabold text-base tracking-tight">
          <img src="/spore.svg" alt="" className="w-6 h-6" />
          SPORE
        </h1>
        <label className="block space-y-1">
          <span className="text-neutral-400">Password</span>
          <input
            type="password"
            autoComplete="current-password"
            autoFocus
            required
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            className="w-full bg-neutral-950 text-neutral-200 border border-neutral-800 rounded px-2 py-1.5 focus:outline-none focus:border-emerald-500/70"
          />
        </label>
        <button
          disabled={busy}
          className="w-full px-3 py-1.5 rounded bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 text-neutral-950 font-semibold cursor-pointer"
        >
          {busy ? 'Checking…' : 'Log in'}
        </button>
        {error && <p role="alert" className="text-rose-400">{error}</p>}
      </form>
    </main>
  );
};
