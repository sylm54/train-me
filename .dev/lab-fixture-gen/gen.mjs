// Lab fixture generator for the train-me feature-test suite.
// Produces the binary assets the lab feature files reference:
//   <sandbox>/sounds/lab-*.wav   clips for <clip> / beatmeter sound
//   <sandbox>/media/lab/*.png    slideshow slides for the media widget
// Zero dependencies: node:zlib + a hand-rolled PNG/WAV encoder.
//
//   node .dev/lab-fixture-gen/gen.mjs [sandbox-dir]
//
// Defaults to the installed app's agent_data directory.

import { deflateSync } from "node:zlib";
import { writeFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";

const SANDBOX =
  process.argv[2] ?? "C:/Users/bldng/AppData/Roaming/com.sylm54.train/agent_data";

// ── PNG (8-bit truecolor) ───────────────────────────────────────────────────

const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c >>> 0;
  }
  return t;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (const b of buf) c = CRC_TABLE[(c ^ b) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length, 0);
  const t = Buffer.from(type, "ascii");
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(Buffer.concat([t, data])), 0);
  return Buffer.concat([len, t, data, crc]);
}

function png(width, height, pixelFn) {
  const raw = Buffer.alloc(height * (1 + width * 3));
  let o = 0;
  for (let y = 0; y < height; y++) {
    raw[o++] = 0; // filter: none
    for (let x = 0; x < width; x++) {
      const [r, g, b] = pixelFn(x, y);
      raw[o++] = r;
      raw[o++] = g;
      raw[o++] = b;
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 2; // color type: truecolor
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw)),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

const W = 480;
const H = 640;

function gradientStripe(base, stripe, everyNth) {
  return (x, y) => {
    const t = y / H;
    const c = base.map((v) => Math.round(v * (0.35 + 0.65 * t)));
    if (y % everyNth === 0) return stripe;
    return c;
  };
}

const slides = [
  // 1: indigo with horizontal stripes
  gradientStripe([70, 80, 200], [235, 240, 255], 64),
  // 2: teal with a big circle
  (x, y) => {
    const d = Math.hypot(x - W / 2, y - H / 2);
    return d < 150 ? [240, 255, 250] : [16, 140, 130];
  },
  // 3: amber diagonal stripes
  (x, y) => ((x + y) % 96 < 48 ? [250, 190, 60] : [180, 110, 20]),
  // 4: rose checker
  (x, y) => {
    const q = (Math.floor(x / 80) + Math.floor(y / 80)) % 2 === 0;
    return q ? [210, 60, 110] : [250, 225, 235];
  },
];

mkdirSync(join(SANDBOX, "media", "lab"), { recursive: true });
slides.forEach((fn, i) => {
  writeFileSync(join(SANDBOX, "media", "lab", `slide-${i + 1}.png`), png(W, H, fn));
});
console.log(`media: wrote ${slides.length} slides -> media/lab/`);

// ── WAV (16-bit PCM mono) ───────────────────────────────────────────────────

const RATE = 22050;

function wav(samples) {
  const data = Buffer.alloc(samples.length * 2);
  for (let i = 0; i < samples.length; i++) {
    const v = Math.max(-1, Math.min(1, samples[i]));
    data.writeInt16LE(Math.round(v * 32767), i * 2);
  }
  const hdr = Buffer.alloc(44);
  hdr.write("RIFF", 0);
  hdr.writeUInt32LE(36 + data.length, 4);
  hdr.write("WAVE", 8);
  hdr.write("fmt ", 12);
  hdr.writeUInt32LE(16, 16);
  hdr.writeUInt16LE(1, 20); // PCM
  hdr.writeUInt16LE(1, 22); // mono
  hdr.writeUInt32LE(RATE, 24);
  hdr.writeUInt32LE(RATE * 2, 28);
  hdr.writeUInt16LE(2, 32);
  hdr.writeUInt16LE(16, 34);
  hdr.write("data", 36);
  hdr.writeUInt32LE(data.length, 40);
  return Buffer.concat([hdr, data]);
}

const n = (sec) => Math.round(sec * RATE);

function ding() {
  const out = new Float64Array(n(0.8));
  for (let i = 0; i < out.length; i++) {
    const t = i / RATE;
    const env = Math.exp(-t * 6);
    out[i] = 0.5 * env * Math.sin(2 * Math.PI * 1320 * t)
           + 0.25 * env * Math.sin(2 * Math.PI * 1980 * t);
  }
  return out;
}

function click() {
  const out = new Float64Array(n(0.06));
  for (let i = 0; i < out.length; i++) {
    const t = i / RATE;
    out[i] = 0.7 * Math.exp(-t * 140) * (Math.random() * 2 - 1);
  }
  return out;
}

function thud(gain = 0.8) {
  const out = new Float64Array(n(0.35));
  for (let i = 0; i < out.length; i++) {
    const t = i / RATE;
    out[i] = gain * Math.exp(-t * 14) * Math.sin(2 * Math.PI * 110 * t);
  }
  return out;
}

function heartbeat() {
  const a = thud(0.8);
  const b = thud(0.55);
  const out = new Float64Array(n(1.1));
  a.forEach((v, i) => (out[i] += v));
  const off = n(0.3);
  b.forEach((v, i) => (out[off + i] !== undefined && (out[off + i] += v)));
  return out;
}

mkdirSync(join(SANDBOX, "sounds"), { recursive: true });
const wavs = {
  "lab-ding.wav": ding(),
  "lab-click.wav": click(),
  "lab-thud.wav": thud(0.85),
  "lab-heartbeat.wav": heartbeat(),
};
for (const [name, samples] of Object.entries(wavs)) {
  writeFileSync(join(SANDBOX, "sounds", name), wav(samples));
}
console.log(`sounds: wrote ${Object.keys(wavs).length} clips -> sounds/`);
