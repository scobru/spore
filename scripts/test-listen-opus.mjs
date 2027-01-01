// Self-check for the browser listener's Opus decoder, without WebCodecs as on many iPhones: node scripts/test-listen-opus.mjs
import assert from 'node:assert/strict';
import { opusDecoder } from '../src/listen/opus.ts';

// 20 ms stereo packets of a 440 Hz tone: ffmpeg -f lavfi -i sine=440:r=48000 -ac 2 -c:a libopus -b:a 16k
const packets = `
eIGnXWx+QOYAAAo/ZEz957RZMyZPVvFdvcij7lelZct1Y659vvJ9nnxscjJCDR+81TcZqJenGDDyBb11fSS0yB45JtWhqnUe0AM=
eJ9nAef/g17yqJxzzdg/jkxF3Ebc/SXK6E0k/P1S9sfC/jve4ZfgPCA7OtLAroS6y0XmHpg=
eJqyklOqSEoCIGRRXm9U/n41p7K3NuZe613/p/fOod4i1H/od42tqjhnLYSWkg==
eJqykbQcv1JRA7NJfq9nHJe94yiQpM6x59kTdwXhA75B+tz9PATDR/xQMUHRNzkpDMQSYQ+GogEevjQ+Ig==
eJqy33Wc/EWecoNopThRVqE1+md7hBi6QP90/qlavBsREFhnj89gXBxSz6LkHSI=
eJqyl0vdtpSahZfMcqZwaY0f+W5DyPemh9KDtzA/KPpCQ0BNIJPPAoZazKMIEg==
eJqy33Wc/ElKIjKjnGsr31rZ/Uv3O2Af3HDbgDHkboy+kqG1ec251EFdlRVkF8zmjJKrPYcF
eJqykk/ZyaE+VH2iNWNZYBsvbTqJqrqhjpOn1pIqXZYh7+3sPMGlivT8E4kJIsS5nTR1Ag==
eJqyklbOIil/KcEpM63iNOslhI1cZSBECKK0HXsQ/nq3c/nKaXXck++ZG6NVLL49sg==
SJo6n3Wc/EkOxkCLT8b3mGFeo6DmVq2akzu5fgr7b88slzBnyonoTp21fyfBkOog
SJo6UlbOI4c26QIdq39KgPcUmbBfdHHAH+4DpxZU9wy7yaaMdifKMUf5oC25s0o=
SJo6n3Wc/ElKL44Rjt6rA8mxsR9979ig+6ZvWh2iNJe+abK1EHnWUwg=
SJo6UlFFAKzSQmRG5dkJffGeQHC3E4v5meWWUJBAOCx5SFWA
SJo6UbQcv1IoeqpEs2VjEw7Kku8e0GSmLdLxvtVk6i92jdf6h69cFyEj/ehc
SJo6n3Wc/EXQs5DyVWNmJSeV3rM22CmMeNyryJPui1VY+4lYvxHE9jTBf+5zZmA=
SJo6UlFFAKubWBlQDste21/cas0HfYC67hpqUgK7DbygzMDCYMH+PA==
SJo6n3Wc/EXwXwqCk9a6gU9DLXR9z4YlseZawA==
SJo6UlOqSE6SQXVYBr6LdNFu6Y8CKArCow==
SJo6UlbOIil/W/HFIEzOm25jjUTt6bh8FA==
SJo6n3Wc/EWeWzqDZCoDEFBAHvFpAGf/h93pwhQQ2uFV9FoqqBqrEZIsl4Ji
`.trim().split('\n').map((p) => new Uint8Array(Buffer.from(p, 'base64')));

assert.equal(typeof globalThis.AudioDecoder, 'undefined');
const out = [];
const decoder = opusDecoder((pcm) => out.push(pcm));
await decoder.ready;
for (const packet of packets) decoder.decode(packet);
assert.equal(out.length, packets.length);
assert.ok(out.every((pcm) => pcm.length === 960 * 2), '20 ms of interleaved stereo each');

// Skip the encoder's warm-up, then count the left channel's upward zero crossings.
const left = out.slice(5).flatMap((pcm) => [...pcm].filter((_, i) => i % 2 === 0));
const crossings = left.filter((x, i) => i && left[i - 1] < 0 && x >= 0).length;
const hz = (crossings / left.length) * 48_000;
assert.ok(Math.abs(hz - 440) < 10, `440 Hz, got ${hz}`);
assert.ok(Math.max(...left) > 1000, 'audible');

decoder.close();
decoder.decode(packets[0]);
assert.equal(out.length, packets.length, 'nothing after close');
console.log('listen opus: ok');
