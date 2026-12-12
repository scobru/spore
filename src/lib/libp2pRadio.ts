// libp2p radio's wire format, shared by Spore and the browser listener (listen.html): the radio
// protocol and its invite codes. No Tauri imports, so plain web pages can use it.

/** Radio: listeners open it to the broadcaster and send their invite's ticket; the broadcaster
 * then sends one Opus packet per message. A listener on the relayed stream sends `<ticket> stream`
 * instead: then the channel only tells the broadcaster it's there, and the broadcaster sends the
 * stream's new ticket on it when the stream moves to another relay. */
export const RADIO_PROTOCOL = '/spore/radio/1';

/** Radio invite codes for libp2p mode: no answer code needed. `stream`, the relayed stream's
 * ticket, is optional: without it (or from an older Spore), listeners dial the broadcaster. */
const INVITE_PREFIX = 'lp2p:';

export const isLibp2pInvite = (code: string): boolean => code.trim().startsWith(INVITE_PREFIX);

export function encodeLibp2pInvite(peer: string, hint: string, ticket: string, stream: string | null): string {
  return INVITE_PREFIX + btoa(JSON.stringify({ peer, hint, ticket, ...(stream ? { stream } : {}) }));
}

export function decodeLibp2pInvite(code: string): { peer: string; hint?: string; ticket: string; stream?: string } {
  const parsed = JSON.parse(atob(code.trim().slice(INVITE_PREFIX.length))) as {
    peer?: unknown;
    hint?: unknown;
    ticket?: unknown;
    stream?: unknown;
  };
  if (
    typeof parsed.peer !== 'string' ||
    typeof parsed.ticket !== 'string' ||
    (parsed.hint !== undefined && typeof parsed.hint !== 'string') ||
    (parsed.stream !== undefined && typeof parsed.stream !== 'string')
  ) {
    throw new Error('That libp2p invite code is malformed or from an older Spore');
  }
  return { peer: parsed.peer, hint: parsed.hint as string | undefined, ticket: parsed.ticket, stream: parsed.stream as string | undefined };
}
