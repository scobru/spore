// SporeFM hub: lists live stations on the web so people without a Freenet node can find them.
// A station with an lp2p: invite can be heard in any browser through SporeFM's listen page, which its short
// link opens: the link has only the room, and the page asks the hub for the current invite.

export const DEFAULT_HUB_URL = 'https://sporefm.scobrudot.dev';

export interface HubStation {
  /** Stable per install (the radio room id): the hub's key for this station. */
  room: string;
  station_name: string;
  dj_name: string;
  genre: string;
  now_playing: string;
  /** `spore:radio:<room>`, for listeners with Spore. */
  link: string;
  /** `lp2p:` invite for browser listeners; empty if libp2p isn't working. */
  invite: string;
}

const base = (hubUrl: string) => hubUrl.replace(/\/+$/, '');

/** The station's short link: opens in any browser, and stays the same from one broadcast to the next. */
export const shortLink = (hubUrl: string, room: string): string => `${base(hubUrl)}/r/${room}`;

// Proves to the hub that later updates for this room come from the same install.
function hubSecret(): string {
  let secret = localStorage.getItem('spore_hub_secret');
  if (!secret) {
    secret = crypto.randomUUID();
    localStorage.setItem('spore_hub_secret', secret);
  }
  return secret;
}

/** Puts the station on the hub (live: true), on its public list if `listed`, or takes it off (live: false). */
export async function announceToHub(hubUrl: string, station: HubStation, live: boolean, listed: boolean): Promise<void> {
  // Its own path, not a flag: a hub too old to know unlisted stations refuses them instead of listing them.
  const res = await fetch(`${base(hubUrl)}/api/${listed ? 'live' : 'unlisted'}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ ...station, live, secret: hubSecret() }),
    keepalive: !live, // let the unlist go out even if the window is closing
  });
  if (res.status === 403) throw new Error('SporeFM hub: this link belongs to another Spore. Stop the broadcast and generate a new room link.');
  if (!res.ok) throw new Error(`SporeFM hub: HTTP ${res.status}`);
}
