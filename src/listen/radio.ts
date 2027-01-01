// Tuning in to a Spore libp2p broadcast from a plain web page: a libp2p-rtc node runs in the page
// (the published @libp2p-rtc/web SDK), Opus is decoded in opus.ts, and the PCM plays through Spore's
// own jitter buffer (startPcmPlayback). The flow mirrors Libp2pLink.listenRadio in
// src/lib/libp2p.ts: the relay's copy of the stream first, the broadcaster directly as fallback.
import { RtcChannel, RtcNode, RtcSubscription } from 'https://free-network.github.io/libp2p-rtc/web/dist/index.js';
import { decodeLibp2pInvite, parseRadioMessage, RADIO_PROTOCOL, RADIO_PROTOCOL_V2, type RadioMeta } from '../lib/libp2pRadio';
import { startPcmPlayback } from '../lib/rtc';
import { opusDecoder } from './opus';

export type ConnState = 'connecting' | 'connected' | 'disconnected';
export type Route = 'relay' | 'direct';

export interface TuneInCallbacks {
  /** What to play, silent until tuned in. Called before tuneIn first awaits: iOS only lets play() start inside the click. */
  onStream: (stream: MediaStream) => void;
  onState: (state: ConnState) => void;
  onRoute: (route: Route) => void;
  /** Frames lost on the way to us (on the relay, or dropped by the broadcaster), as they're reported. */
  onLost: (frames: number) => void;
  /** The station's name, genre, DJ and title, from stations that send them (radio/2). */
  onStation: (meta: RadioMeta) => void;
}

let node: Promise<RtcNode> | null = null;
/** The page's libp2p-rtc node, started on first use; its identity persists in localStorage. */
export function startNode(): Promise<RtcNode> {
  node ??= RtcNode.start({ storage: 'spore-listener' }).catch((err) => {
    node = null;
    throw err;
  });
  return node;
}

/** How long to wait before telling the broadcaster we're listening again. */
const PRESENCE_RETRY_MS = 10_000;

/**
 * Tunes in to the broadcast an `lp2p:` invite points at; plays into `cb.onStream`'s stream and resolves
 * to a stop function. Call it from a click handler: the AudioContext is created before the first await.
 */
export async function tuneIn(inviteCode: string, cb: TuneInCallbacks): Promise<() => void> {
  const invite = decodeLibp2pInvite(inviteCode);
  const protocol = invite.v2 ? RADIO_PROTOCOL_V2 : RADIO_PROTOCOL;
  // Ours for this tune-in: the broadcaster counts us as one listener across reconnects.
  const ticket = invite.ticket ?? crypto.randomUUID();
  const { ctx, pcm, stream } = startPcmPlayback();
  cb.onStream(stream);
  const opus = opusDecoder((frame) => pcm.push(frame));
  let stopped = false;
  let channel: RtcChannel | null = null;
  let sub: RtcSubscription | null = null;
  const stop = () => {
    stopped = true;
    channel?.reset();
    sub?.close();
    opus.close();
    void ctx.close().catch(() => {});
  };
  const onPacket = (e: Event) => {
    const message = (e as CustomEvent<Uint8Array>).detail;
    if (!invite.v2) return opus.decode(message);
    const parsed = parseRadioMessage(message);
    if (!parsed) return console.warn("[listen] dropping a message of a type we don't know");
    if ('meta' in parsed) return !stopped && cb.onStation(parsed.meta);
    opus.decode(parsed.audio);
  };
  const onHeader = (e: Event) => {
    const parsed = parseRadioMessage((e as CustomEvent<Uint8Array>).detail);
    if (parsed && 'meta' in parsed && !stopped) cb.onStation(parsed.meta);
  };
  const ended = () => !stopped && cb.onState('disconnected');

  try {
    await opus.ready;
    const rtc = await startNode();

    // The broadcaster sends us the packets itself.
    const direct = async () => {
      const ch = await rtc.open(invite.peer, protocol, { hint: invite.hint });
      await ch.write(ticket);
      if (stopped) return ch.reset();
      channel?.reset();
      channel = ch;
      cb.onRoute('direct');
      cb.onState('connected');
      ch.addEventListener('message', onPacket);
      ch.addEventListener('gap', (e) => cb.onLost((e as CustomEvent<number>).detail));
      ch.addEventListener('stalled', () => cb.onState('disconnected'));
      ch.addEventListener('resumed', () => cb.onState('connected'));
      ch.addEventListener('eof', ended);
      ch.addEventListener('closed', ended);
    };

    // A relay copies the broadcast to us; if that breaks for good, tune in directly.
    const subscribe = async (streamTicket: string) => {
      const s = await rtc.subscribe(streamTicket);
      if (stopped) return s.close();
      sub?.close();
      sub = s;
      cb.onRoute('relay');
      cb.onState('connected');
      s.addEventListener('message', onPacket);
      s.addEventListener('header', onHeader);
      s.addEventListener('gap', (e) => cb.onLost((e as CustomEvent<number>).detail));
      s.addEventListener('eof', ended);
      s.addEventListener('closed', (e) => {
        const error = (e as CustomEvent<{ message: string } | null>).detail;
        if (!error || sub !== s || stopped) return;
        console.warn(`[listen] the relayed stream broke (${error.message}); tuning in directly`);
        sub = null;
        cb.onState('connecting');
        direct().catch((err) => {
          console.warn('[listen] tuning in directly failed too:', err);
          cb.onState('disconnected');
        });
      });
    };

    if (invite.stream) {
      await subscribe(invite.stream).catch((err) => console.warn('[listen] the relayed stream failed, tuning in directly:', err));
    }
    if (!sub) await direct();

    // Tells the broadcaster we're listening (it counts us by this channel), and brings the
    // stream's new ticket when it moves relays. Audio doesn't depend on it, so it's retried
    // quietly while we're on the relay: the broadcaster may not be reachable yet.
    const presence = (): void => {
      if (stopped || !sub) return;
      const retry = () => !stopped && sub && setTimeout(presence, PRESENCE_RETRY_MS);
      rtc
        .open(invite.peer, protocol, { hint: invite.hint })
        .then(async (ch) => {
          await ch.write(`${ticket} stream`);
          if (stopped || !sub) return ch.reset();
          channel = ch;
          const text = new TextDecoder();
          ch.addEventListener('message', (e) => {
            const moved = text.decode((e as CustomEvent<Uint8Array>).detail);
            subscribe(moved).catch((err) => console.warn('[listen] following the stream to its new relay failed:', err));
          });
          ch.addEventListener('closed', () => {
            if (channel !== ch) return; // replaced, e.g. by tuning in directly
            channel = null;
            retry();
          });
        })
        .catch((err) => {
          console.warn("[listen] can't reach the broadcaster, so it doesn't count us; listening through the relay, retrying:", err);
          retry();
        });
    };
    presence();
  } catch (err) {
    stop();
    throw err;
  }
  return stop;
}
