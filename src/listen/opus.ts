// libopus in WebAssembly, not WebCodecs: AudioDecoder is missing in Safari before 26, so on many iPhones.
import { OpusDecoder } from 'opus-decoder';

const toInt16 = (x: number) => Math.max(-32768, Math.min(32767, Math.round(x * 32767)));

/** Decodes Opus packets to interleaved stereo Int16 PCM, the format Spore's PcmPlayer takes. Await `ready` first. */
export function opusDecoder(push: (pcm: Int16Array) => void) {
  const decoder = new OpusDecoder(); // 48 kHz stereo by default, like Spore's broadcasts
  let closed = false;
  return {
    ready: decoder.ready,
    decode(packet: Uint8Array) {
      if (closed) return;
      const { channelData, samplesDecoded, errors } = decoder.decodeFrame(packet);
      if (errors.length) console.warn('[listen] bad Opus packet:', errors[0].message);
      if (!samplesDecoded) return;
      const pcm = new Int16Array(samplesDecoded * 2);
      for (let i = 0; i < samplesDecoded; i++) {
        pcm[2 * i] = toInt16(channelData[0][i]);
        pcm[2 * i + 1] = toInt16(channelData[1][i]);
      }
      push(pcm);
    },
    close() {
      if (closed) return;
      closed = true;
      void decoder.ready.then(() => decoder.free());
    },
  };
}
