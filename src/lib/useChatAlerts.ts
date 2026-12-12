import { useEffect, useRef, useState } from 'react';
import { lobby, lobbyMessages } from './freenetLobby';

/** Peers' clocks drift; messages this much older than app start still count as new. */
const SKEW_MS = 2 * 60_000;

let audio: AudioContext | null = null;

/** Short, quiet two-note blip. */
function blip() {
  audio ??= new AudioContext();
  void audio.resume();
  const t = audio.currentTime;
  const osc = audio.createOscillator();
  const gain = audio.createGain();
  osc.frequency.setValueAtTime(660, t);
  osc.frequency.setValueAtTime(880, t + 0.08);
  gain.gain.setValueAtTime(0.06, t);
  gain.gain.exponentialRampToValueAtTime(0.001, t + 0.25);
  osc.connect(gain).connect(audio.destination);
  osc.start(t);
  osc.stop(t + 0.25);
}

/** Unread count for the Chat tab, plus a sound when someone writes while you aren't looking. */
export function useChatAlerts(myPeerId: string, chatOpen: boolean): number {
  const [unread, setUnread] = useState(0);
  const chatOpenRef = useRef(chatOpen);
  chatOpenRef.current = chatOpen;
  const known = useRef(new Set<string>());
  const since = useRef(Date.now() - SKEW_MS);

  useEffect(
    () =>
      lobby.subscribe((state) => {
        const fresh = lobbyMessages(state).filter(
          (m) => !known.current.has(m.id) && m.peer_id !== myPeerId && m.ts > since.current
        );
        if (!fresh.length) return;
        fresh.forEach((m) => known.current.add(m.id));
        if (!chatOpenRef.current) setUnread((n) => n + fresh.length);
        if (!chatOpenRef.current || !document.hasFocus()) blip();
      }),
    [myPeerId]
  );

  useEffect(() => {
    if (chatOpen) setUnread(0);
  }, [chatOpen]);

  return chatOpen ? 0 : unread;
}
