import { convertFileSrc } from '@tauri-apps/api/core';

/** What an audio element loads to play a local file. On Linux it is the app's own server (src-tauri/src/media.rs). */
export function trackUrl(path: string): string {
  const server = (window as { __SPORE_MEDIA__?: string }).__SPORE_MEDIA__;
  return server ? `${server}?path=${encodeURIComponent(path)}` : convertFileSrc(path);
}
