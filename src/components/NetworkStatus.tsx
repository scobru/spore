import { useEffect, useState } from 'react';
import { Radio } from 'lucide-react';
import { libp2p, Reachability } from '../lib/libp2p';
import { usingLibp2p } from '../lib/rtc';

const POLL_MS = 5000;

const REACHABILITY: Record<Reachability, { icon: string; title: string }> = {
  public: { icon: 'text-emerald-400 animate-pulse', title: 'libp2p-rtc: reachable directly (open NAT / public IP)' },
  relayed: { icon: 'text-amber-400 animate-pulse', title: 'libp2p-rtc: reachable through relays (behind NAT)' },
  disconnected: { icon: 'text-rose-500', title: 'libp2p-rtc: disconnected' },
};

/** libp2p-rtc's reachability, polled while libp2p mode is on (switching modes reloads the app). */
function useReachability(enabled: boolean): Reachability {
  const [reachability, setReachability] = useState<Reachability>('disconnected');
  useEffect(() => {
    if (!enabled) return;
    let stopped = false;
    const poll = () =>
      libp2p.reachability().then(
        (r) => !stopped && setReachability(r),
        (err) => {
          console.warn('[libp2p] reading the node status failed:', err);
          if (!stopped) setReachability('disconnected');
        }
      );
    void poll();
    const timer = setInterval(poll, POLL_MS);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
  }, [enabled]);
  return reachability;
}

/** The header's network line: Freenet, and libp2p-rtc with its reachability in libp2p mode. */
export function NetworkStatus() {
  const libp2pMode = usingLibp2p();
  const reachability = useReachability(libp2pMode);
  const { icon, title } = REACHABILITY[reachability];
  return (
    <>
      <div className="flex items-center gap-1.5 text-neutral-400">
        <Radio className="w-3 h-3 text-emerald-400 animate-pulse" />
        <b className="text-[11px] text-emerald-400">Freenet</b>
      </div>
      {libp2pMode && (
        <div className="flex items-center gap-1.5" title={title} aria-label={title}>
          <Radio className={`w-3 h-3 ${icon}`} />
          <b className="text-[11px] text-sky-400">libp2p-rtc</b>
        </div>
      )}
    </>
  );
}
