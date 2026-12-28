// jamjar in the browser: nothing to install, Opus + framing from the
// jamjar-wasm module, timing from WebAudio. Headphones strongly advised
// (the mic must never hear your own speakers).
import init, { JsJam } from './jamjam.js';

const qs = new URLSearchParams(location.search);
const ADDR = qs.get('u');
const CODE = qs.get('t') || '';
const NAME = qs.get('n') || 'web';
const TONE = qs.has('tone'); // debug: synthetic signal, no mic needed
const $ = (id) => document.getElementById(id);
const st = $('st');
$('who').textContent = 'joining ' + ADDR + ' as ' + NAME;

const WORKLET = `class Cap extends AudioWorkletProcessor {
  process(inputs) { const i = inputs[0]; if (i && i[0]) this.port.postMessage(i[0].slice(0)); return true; }
}
registerProcessor('jamcap', Cap);`;

let jam, ws, ctx, master;
let offset = 0, t0 = 0, bpm = 120, bpi = 4, iv = 2, frames = 9600;
let started = false, closed = false, pongs = [];
let nextBeat = 0, bucketN = -1, micPos = 0, micBucket = null;

function wsUrl() { return (location.protocol === 'https:' ? 'wss' : 'ws') + '://' + ADDR + '/'; }

async function join() {
  $('go').disabled = true;
  st.textContent = 'loading audio engine…';
  await init();
  jam = new JsJam();
  ctx = new AudioContext({ sampleRate: 48000 });
  if (ctx.sampleRate !== 48000) {
    st.textContent = 'this device runs audio at ' + ctx.sampleRate +
      ' Hz; jamjar needs 48000 Hz.';
    return;
  }
  master = ctx.createGain();
  master.gain.value = 0.9;
  master.connect(ctx.destination);
  st.textContent = 'connecting…';
  ws = new WebSocket(wsUrl());
  ws.binaryType = 'arraybuffer';
  ws.onopen = () => ws.send(JSON.stringify(
    { type: 'join', room: 'session', token: CODE, name: NAME }));
  ws.onmessage = (ev) => {
    if (typeof ev.data === 'string') {
      const m = JSON.parse(ev.data);
      if (m.type === 'welcome') onWelcome(m);
      else if (m.type === 'pong')
        pongs.push({ t0: m.t0, t1: m.t1, t2: m.t2, t3: Date.now() / 1000 });
      else if (m.type === 'error') st.textContent = 'hub says: ' + m.why;
      else if (m.type === 'kick') st.textContent = 'kicked: ' + (m.why || '');
    } else if (started) {
      try { play(jam.decodeFrame(new Uint8Array(ev.data), frames)); }
      catch (e) { console.warn('decode', e); }
    }
  };
  ws.onclose = () => { if (!closed) st.textContent = 'connection closed'; };
  ws.onerror = () => { st.textContent = 'cannot reach the hub at ' + ADDR; };
}

async function onWelcome(m) {
  bpm = m.bpm; bpi = m.bpi; t0 = m.t0_millis;
  iv = bpi * 60 / bpm;
  frames = Math.round(iv * 48000);
  st.textContent = 'syncing clocks\u2026';
  try { await syncClocks(); } catch (e) { console.warn('sync', e); }
  started = true;
  nextBeat = Math.max(0, Math.ceil((hubNow() - t0 / 1000) / (60 / bpm)));
  bucketN = bucketIndex();
  micBucket = new Float32Array(frames);
  micPos = 0;
  setInterval(tick, 250);
  st.textContent = 'in session as ' + NAME + (TONE ? ' [test tone]' : '') +
    ' \u2014 play when the click starts';
  $('stop').hidden = false;
  // capture is best-effort: without it we still hear everyone (listen-only),
  // and a failure here must never strand the status text above.
  try { startCapture(); } catch (e) { micDenied(e); }
}

async function syncClocks() {
  for (let i = 0; i < 4; i++) {
    ws.send(JSON.stringify({ type: 'ping', t0: Date.now() / 1000 }));
    await new Promise((r) => setTimeout(r, 120));
  }
  let best = null;
  for (const s of pongs) {
    const delay = (s.t3 - s.t0) - (s.t2 - s.t1);
    if (!best || delay < best.delay)
      best = { delay, off: ((s.t1 - s.t0) + (s.t2 - s.t3)) / 2 };
  }
  if (best) offset = best.off;
  pongs.length = 0;
}

const hubNow = () => Date.now() / 1000 + offset;
// audio-clock time for a unix-wall timestamp, evaluated now
const atOf = (unixSec) => unixSec - offset + (ctx.currentTime - Date.now() / 1000);

function play({ n, player, pcm }) {
  const at = atOf(t0 / 1000 + n * iv);
  if (at < ctx.currentTime - 0.25) return; // older than the one-interval grace
  const buf = ctx.createBuffer(1, pcm.length, 48000);
  buf.copyToChannel(pcm, 0);
  const src = ctx.createBufferSource();
  src.buffer = buf;
  src.connect(master);
  src.start(Math.max(at, ctx.currentTime + 0.01));
}

function tick() {
  if (!started) return;
  const beat = 60 / bpm;
  while (atOf(t0 / 1000 + nextBeat * beat) < ctx.currentTime + 2.0) {
    clickAt(Math.max(atOf(t0 / 1000 + nextBeat * beat), ctx.currentTime + 0.01),
      nextBeat % bpi === 0);
    nextBeat++;
  }
}

function clickAt(at, accent) {
  const o = ctx.createOscillator(), g = ctx.createGain();
  o.frequency.value = accent ? 1500 : 1000;
  g.gain.setValueAtTime(accent ? 0.5 : 0.25, at);
  g.gain.exponentialRampToValueAtTime(0.001, at + 0.05);
  o.connect(g); g.connect(master);
  o.start(at); o.stop(at + 0.06);
}

const bucketIndex = () => Math.floor((hubNow() - t0 / 1000) / iv);

function micDenied(e) {
  // insecure origins have NO navigator.mediaDevices at all (it is undefined,
  // not a rejected promise) — the browser only hands the mic to https or
  // localhost. Degrade to listen-only instead of stranding the join flow.
  const insecure = !window.isSecureContext;
  st.textContent += insecure
    ? ' \u2014 browser blocks the mic on plain http, so: listening only. '
      + 'Ask your host for the https link (current hubs have it on by default), '
      + 'or open the jam through localhost.'
    : ' \u2014 no mic (' + ((e && e.name) || 'denied')
      + '), listening only';
}

function startCapture() {
  if (TONE) {
    setInterval(() => {
      const out = new Float32Array(4800);
      const t = Date.now() / 1000;
      for (let i = 0; i < out.length; i++)
        out[i] = 0.4 * Math.sin(2 * Math.PI * 220 * (t + i / 48000));
      pushChunk(out);
    }, 100);
    return;
  }
  navigator.mediaDevices.getUserMedia({
    audio: { echoCancellation: false, noiseSuppression: false, autoGainControl: false },
  })
    .then((stream) => {
      const node = ctx.createMediaStreamSource(stream);
      return ctx.audioWorklet
        .addModule(URL.createObjectURL(new Blob([WORKLET], { type: 'text/javascript' })))
        .then(() => {
          const w = new AudioWorkletNode(ctx, 'jamcap');
          node.connect(w); // deliberately NOT connected to destination
          w.port.onmessage = (e) => pushChunk(e.data);
        });
    })
    .catch((e) => micDenied(e));
}

function pushChunk(chunk) {
  const cur = bucketIndex();
  if (cur !== bucketN) {
    flush(bucketN);
    bucketN = cur;
    micPos = 0;
    micBucket = new Float32Array(frames);
  }
  if (!micBucket) return;
  const take = Math.min(chunk.length, frames - micPos);
  micBucket.set(chunk.subarray(0, take), micPos);
  micPos += take;
}

function flush(n) {
  if (n < 0 || micPos <= 0 || !ws || ws.readyState !== 1) return;
  try {
    ws.send(jam.encodeFrame(micBucket, n));
  } catch (e) {
    console.warn('encode', e);
  }
}

$('go').addEventListener('click', join);
$('stop').addEventListener('click', () => {
  closed = true;
  try { ws.close(); } catch (e) {}
  try { ctx.close(); } catch (e) {}
  st.textContent = 'left the session';
});
