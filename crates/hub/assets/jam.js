// jamjar in the browser: nothing to install, Opus + framing from the
// jamjar-wasm module, timing from WebAudio. Headphones strongly advised
// (the mic must never hear your own speakers).
import init, { JsJam } from './jamjam.js';

const qs = new URLSearchParams(location.search);
// which room we ask for: ?m=jam / ?m=record, or the big cards below.
// The hub stays boss — Welcome.mode is the truth and routes the page.
const MODEQ = (qs.get('m') || '').toLowerCase();
let wantLive = MODEQ !== 'record';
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

let jam, ws, ctx, master, revSend, rev;
let offset = 0, t0 = 0, bpm = 120, bpi = 4, iv = 2, frames = 9600;
let started = false, closed = false, pongs = [];
let kicked = false, retries = 0;
// interval handles (audit M4): exactly one of each, cleared on Leave
let tickTimer = null, netTimer = null, tapeTimer = null;
let capStream = null; // the getUserMedia stream, so Leave can free the mic
let nextBeat = 0, bucketN = -1, micPos = 0, micBucket = null;
let bitrate = 96000;
// listener-side mixer: per remote player {vol, pan, mute}, my own card
// saved on the hub (survives device switches) and in localStorage
const mix = { vol: {}, pan: {}, mute: {} };
const chan = new Map(); // player -> {gain, pan}
// network story
let sent = 0, heard = 0, dropouts = 0, rttMs = 0;
let lastDrop = 0, catchTimer = 0;
// LIVE fold (jam room): ephemeral mix, nothing recorded — docs/LIVE-WIRE.md
let MODE = 'grid';
let liveKey = null, ourSalt = null, liveSeq = 0n;
let liveSent = 0, liveHeard = 0;
let liveFifo = new Float32Array(0);
let liveChain = Promise.resolve();
// rehearsal tape: our own capture, hub-stamped, JTP1 chunks (LIVE-MODE.md)
let tapeClaim = null, tapeOn = false, tapeLog = [];
let tapeAnchor = { u: 0, p: 0 };
function tapeNowMs() {
  return Math.round((tapeAnchor.u + (Date.now() - tapeAnchor.p) / 1000) * 1000);
}
const liveSrc = new Map();  // salt key -> fold source
const saltKey = (u) => u.join('.');

// hub-side valid_name restricts players to [A-Za-z0-9_-], but the page is
// also reachable with an attacker-chosen ?n=, so never trust it raw
// one charset on every JS surface (audit L7): attribute-safe incl. backtick
const esc = (v) => String(v).replace(/[&<>"'`]/g, (c) =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;', '`': '&#96;' }[c]));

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
    $('go').disabled = false;
    return;
  }
  master = ctx.createGain();
  master.gain.value = 0.9;
  master.connect(ctx.destination);
  // master reverb send: one synth IR, listener-side only (stems stay dry)
  rev = ctx.createConvolver();
  const irLen = Math.floor(ctx.sampleRate * 1.4);
  const ir = ctx.createBuffer(2, irLen, ctx.sampleRate);
  for (let c = 0; c < 2; c++) {
    const d = ir.getChannelData(c);
    for (let i = 0; i < irLen; i++)
      d[i] = (Math.random() * 2 - 1) * Math.pow(1 - i / irLen, 2.6);
  }
  rev.buffer = ir;
  revSend = ctx.createGain();
  revSend.gain.value = 0;
  master.connect(revSend); revSend.connect(rev); rev.connect(ctx.destination);
  loadMixPrefs();
  st.textContent = 'connecting…';
  ws = new WebSocket(wsUrl());
  ws.binaryType = 'arraybuffer';
  ws.onopen = () => ws.send(JSON.stringify(
    { type: 'join', room: 'session', token: CODE, name: NAME, live: wantLive }));
  ws.onmessage = (ev) => {
    if (typeof ev.data === 'string') {
      const m = JSON.parse(ev.data);
      if (m.type === 'welcome') onWelcome(m);
      else if (m.type === 'pong') {
        pongs.push({ t0: m.t0, t1: m.t1, t2: m.t2, t3: Date.now() / 1000 });
        // best guess of the hub clock: t1 plus half the round trip
        tapeAnchor = { u: m.t1 + (Date.now() / 1000 - m.t0) / 2, p: Date.now() };
      }
      else if (m.type === 'room_stats') drawNet(m.players);
      else if (m.type === 'error') st.textContent = 'hub says: ' + m.why;
      else if (m.type === 'kick') {
        kicked = true;
        st.textContent = 'kicked: ' + (m.why || '');
      }
      else if (m.type === 'live_roster') liveRoster(m.peers);
      else if (m.type === 'tape_ready') tapeReady();
      else if (m.type === 'tape_error') tapeRefused(m.why);
      else if (m.type === 'chat') chatAdd(m.from, m.text, false);
      else if (m.type === 'deck_state') deckState(m.slots, m.playing);
    } else if (MODE === 'jam') {
      liveIn(new Uint8Array(ev.data));
    } else if (started) {
      try { play(jam.decodeFrame(new Uint8Array(ev.data), frames)); }
      catch (e) { console.warn('decode', e); }
    }
  };
  ws.onclose = () => {
    if (closed) return;
    if (kicked) { st.textContent = 'not reconnecting - the hub said no'; return; }
    // the invite lives in the URL, so a reload IS a rejoin: retry with a
    // gentle backoff until the hub or the person at the keyboard wins
    retries++;
    const wait = Math.min(500 * retries, 4000);
    st.textContent = 'connection closed - rejoining in ' + (wait / 1000).toFixed(0) +
      ' s (try ' + retries + ')';
    setTimeout(() => { if (!closed) location.reload(); }, wait);
  };
  ws.onerror = () => { st.textContent = 'cannot reach the hub at ' + ADDR; };
}

async function onWelcome(m) {
  if (m.mode === 'jam') return startLive(m);
  bpm = m.bpm; bpi = m.bpi; t0 = m.t0_millis;
  bitrate = m.bitrate || 96000;
  iv = bpi * 60 / bpm;
  frames = Math.round(iv * 48000);
  st.textContent = 'syncing clocks\u2026';
  try { await syncClocks(); } catch (e) { console.warn('sync', e); }
  started = true;
  nextBeat = Math.max(0, Math.ceil((hubNow() - t0 / 1000) / (60 / bpm)));
  bucketN = bucketIndex();
  micBucket = new Float32Array(frames);
  micPos = 0;
  tickTimer ??= setInterval(tick, 250);
  netTimer ??= setInterval(pumpNet, 5000);
  buildMixer(m.players || []);
  try { fetchMix(); } catch (e) {}
  st.textContent = 'in session as ' + NAME + (TONE ? ' [test tone]' : '') +
    ' \u2014 play when the click starts';
  $('stop').hidden = false;
  $('ctl').hidden = false;
  $('chat').hidden = false;
  // capture is best-effort: without it we still hear everyone (listen-only),
  // and a failure here must never strand the status text above.
  try { startCapture(); } catch (e) { micDenied(e); }
}

async function syncClocks() {
  for (let i = 0; i < 4; i++) {
    ws.send(JSON.stringify({ type: 'ping', t0: Date.now() / 1000 }));
    await new Promise((r) => setTimeout(r, 120));
  }
  pumpRtt();
}

// newest pong pair wins; the hub stamps both ends so clock skew cancels
function pumpRtt() {
  let best = null;
  for (const s of pongs) {
    const delay = (s.t3 - s.t0) - (s.t2 - s.t1);
    const cand = { delay, off: ((s.t1 - s.t0) + (s.t2 - s.t3)) / 2 };
    if (!best || delay < best.delay) best = cand;
  }
  if (best) {
    rttMs = Math.max(0, best.delay * 1000);
    // the offset estimate only comes from the initial sync burst; later
    // pings refresh RTT without nudging the grid clock
    if (!started) offset = best.off;
  }
  pongs.length = 0;
}

function pumpNet() {
  if (!started) return;
  if (MODE === 'jam') { liveStats(); return; }
  ws.send(JSON.stringify({ type: 'stats', sent, heard, dropouts, rtt_ms: rttMs }));
  ws.send(JSON.stringify({ type: 'ping', t0: Date.now() / 1000 }));
  setTimeout(pumpRtt, 400);
}

function drawNet(players) {
  const others = (players || [])
    .filter((p) => p.name !== NAME)
    .map((p) => {
      const cls = p.rtt_ms > 400 ? 'bad' : p.rtt_ms > 180 ? 'mid' : 'ok';
      return '<span class="' + cls + '">' + esc(p.name) + ' ' +
        p.rtt_ms.toFixed(0) + 'ms' +
        (p.dropouts > 3 ? ' \u22a1' + p.dropouts : '') + '</span>';
    }).join(' \u00b7 ');
  $('net').dataset.others = others;
  $('net').textContent = '';
  $('net').insertAdjacentHTML('beforeend',
    'me ' + rttMs.toFixed(0) + ' ms' + (others ? ' \u00b7 ' : ''));
  $('net').insertAdjacentHTML('beforeend', others);
}

const hubNow = () => Date.now() / 1000 + offset;
// audio-clock time for a unix-wall timestamp, evaluated now
const atOf = (unixSec) => unixSec - offset + (ctx.currentTime - Date.now() / 1000);

function chanFor(player) {
  let c = chan.get(player);
  if (!c) {
    c = { gain: ctx.createGain(), pan: ctx.createStereoPanner() };
    c.gain.gain.value = mix.vol[player] ?? 1;
    c.pan.pan.value = mix.pan[player] ?? 0;
    if (mix.mute[player]) c.gain.gain.value = 0;
    c.gain.connect(c.pan); c.pan.connect(master);
    chan.set(player, c);
    addMixRow(player);
  }
  return c;
}

function play({ n, player, pcm }) {
  // The audio of interval n is finished being captured AT boundary n+1,
  // so it can only be heard during window n+1 — the native client mixes
  // the previous interval into the current one (client/main.rs play()).
  // Scheduling at boundary n would drop every single arrival.
  const at = atOf(t0 / 1000 + (n + 1) * iv);
  if (at < ctx.currentTime - 0.25) {
    // older than the one-interval grace: too late to place on the grid
    dropouts++;
    if (dropouts > lastDrop) {
      lastDrop = dropouts;
      $('late').hidden = false;
      clearTimeout(catchTimer);
      catchTimer = setTimeout(() => { $('late').hidden = true; }, 4000);
    }
    return;
  }
  const buf = ctx.createBuffer(1, pcm.length, 48000);
  buf.copyToChannel(pcm, 0);
  const src = ctx.createBufferSource();
  src.buffer = buf;
  src.connect(chanFor(player).gain);
  src.start(Math.max(at, ctx.currentTime + 0.01));
  heard++;
}

// ---- listener mixer ----
function buildMixer(players) {
  $('rv').addEventListener('input', () => {
    revSend.gain.value = Math.pow(parseFloat($('rv').value), 2);
    saveMixPrefs();
  });
  $('gate').addEventListener('change', saveMixPrefs);
  (players || []).forEach(addMixRow);
}

function addMixRow(player) {
  if (document.getElementById('mx-' + player) || player === NAME) return;
  const row = document.createElement('div');
  row.className = 'mxrow';
  row.id = 'mx-' + player;
  row.innerHTML = '<span class="mxn">' + esc(player) + '</span>' +
    '<input type="range" min="0" max="1.5" step="0.05" title="volume">' +
    '<input type="range" min="-1" max="1" step="0.1" title="pan L/R">' +
    '<label title="mute"><input type="checkbox"></label>';
  const [vol, pan, mute] = row.querySelectorAll('input');
  vol.value = mix.vol[player] ?? 1;
  pan.value = mix.pan[player] ?? 0;
  mute.checked = !!mix.mute[player];
  const apply = () => {
    const c = chan.get(player);
    if (c) {
      c.gain.gain.value = mute.checked ? 0 : parseFloat(vol.value);
      c.pan.pan.value = parseFloat(pan.value);
    }
    mix.vol[player] = parseFloat(vol.value);
    mix.pan[player] = parseFloat(pan.value);
    mix.mute[player] = mute.checked;
    saveMixPrefs();
  };
  vol.addEventListener('input', apply);
  pan.addEventListener('input', apply);
  mute.addEventListener('input', apply);
  if (mix.mute[player] && chan.get(player))
    chan.get(player).gain.gain.value = 0;
  $('mixer').append(row);
}

// mix memory: localStorage first (instant), hub copy wins across devices
let mixSyncT = 0;
function loadMixPrefs() {
  try {
    const m = JSON.parse(localStorage.getItem('jamjar-mix-' + NAME) || 'null');
    if (m) {
      Object.assign(mix.vol, m.vol || {});
      Object.assign(mix.pan, m.pan || {});
      Object.assign(mix.mute, m.mute || {});
      if (typeof m.rev === 'number') { $('rv').value = Math.sqrt(m.rev); revSend.gain.value = m.rev; }
      if (typeof m.gate === 'number') $('gate').checked = m.gate > 0;
    }
  } catch (e) {}
}
function saveMixPrefs() {
  const out = {
    vol: mix.vol, pan: mix.pan, mute: mix.mute,
    rev: Math.pow(parseFloat($('rv').value || 0), 2),
    gate: $('gate').checked ? -50 : 0,
  };
  try { localStorage.setItem('jamjar-mix-' + NAME, JSON.stringify(out)); }
  catch (e) {}
  clearTimeout(mixSyncT);
  mixSyncT = setTimeout(() => {
    // hub copy: the mix follows the name, not the device
    fetch('/api/mix', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name: NAME, mix: out }),
    }).catch(() => {});
  }, 1200);
}
async function fetchMix() {
  try {
    const r = await fetch('/api/mix?n=' + encodeURIComponent(NAME));
    if (r.ok) {
      const m = await r.json();
      if (m && (m.vol || m.pan || m.mute)) {
        Object.assign(mix.vol, m.vol || {});
        Object.assign(mix.pan, m.pan || {});
        Object.assign(mix.mute, m.mute || {});
        if (typeof m.rev === 'number') { $('rv').value = Math.sqrt(m.rev); revSend.gain.value = m.rev; }
        if (typeof m.gate === 'number') $('gate').checked = m.gate > 0;
        // re-apply onto existing rows
        for (const [p, c] of chan) {
          c.gain.gain.value = mix.mute[p] ? 0 : (mix.vol[p] ?? 1);
          c.pan.pan.value = mix.pan[p] ?? 0;
          const row = document.getElementById('mx-' + p);
          if (row) {
            const [v, q, mu] = row.querySelectorAll('input');
            v.value = mix.vol[p] ?? 1; q.value = mix.pan[p] ?? 0;
            mu.checked = !!mix.mute[p];
          }
        }
      }
    }
  } catch (e) {}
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
    // fold rooms: exact 20 ms pacing from a worker clock (main-thread
    // timers throttle to ~1 Hz in background tabs, which would starve
    // the fold — the receiver's bloom absorbs that, but the test source
    // must be honest first)
    if (MODE === 'jam') {
      const step = 960;
      let next = 0; // sample index of the next frame to emit
      const emit = () => {
        const wall = Math.floor(performance.now() * 48);
        let guard = 0;
        while (next <= wall - step && guard++ < 10) {
          const out = new Float32Array(step);
          for (let i = 0; i < step; i++)
            out[i] = 0.4 * Math.sin(2 * Math.PI * 220 * (next + i) / 48000);
          pushChunk(out);
          next += step;
        }
        if (next < wall - step * 10) next = wall; // fell far behind: resync
      };
      // a worker's timers are NOT background-tab throttled; this keeps the
      // fold fed even when nobody is looking at this tab
      try {
        const w = new Worker(URL.createObjectURL(new Blob(
          ['setInterval(() => postMessage(1), 20)'],
          { type: 'text/javascript' })));
        w.onmessage = emit;
      } catch (e) { setInterval(emit, 20); } // file:// or CSP: wall clock
      return;
    }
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
      // Leave must stop the tracks: closing the AudioContext does NOT
      // release the microphone, and the browser keeps its recording
      // indicator lit until the tracks themselves end.
      capStream = stream;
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

// capture-side noise gate (-50 dBFS): keeps room bleed and talkback out
// of the stems; mirrors jamjar_engine::gate one knob at a time
let gateEnv = 0;
function gateChunk(f) {
  if (!$('gate') || !$('gate').checked) { gateEnv = 1; return; }
  const thr = Math.pow(10, -50 / 20);
  const a = Math.exp(-1 / (0.010 * 48000));
  const r = Math.exp(-1 / (0.180 * 48000));
  for (let i = 0; i < f.length; i++) {
    const target = Math.abs(f[i]) > thr ? 1 : 0;
    const c = target > gateEnv ? a : r;
    gateEnv += (target - gateEnv) * (1 - c);
    f[i] *= gateEnv;
  }
}

function pushChunk(chunk) {
  if (micMute) return; // m: silence leaves this machine, not just this mix
  gateChunk(chunk);
  if (MODE === 'jam') return liveFifoPush(chunk);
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
    jam.setBitrate(bitrate);
    ws.send(jam.encodeFrame(micBucket, n));
    sent++;
    if (checking) {
      // what the room hears right now: this take, scheduled exactly like
      // any arriving upload (one interval of honest delay)
      play({ n, player: 'you', pcm: micBucket.slice(0) });
    }
  } catch (e) {
    console.warn('encode', e);
  }
}

// ================= LIVE fold =================

function hexBytes(h) {
  const b = new Uint8Array(h.length >> 1);
  for (let i = 0; i < b.length; i++) b[i] = parseInt(h.substr(i * 2, 2), 16);
  return b;
}

async function startLive(m) {
  MODE = 'jam';
  bitrate = m.bitrate || 96000;
  if (!window.isSecureContext || !crypto.subtle) {
    st.textContent = 'live rooms need https or localhost (WebCrypto).';
    return;
  }
  if (!m.live_key) {
    st.textContent = 'fold room, but this hub sent no live key \u2014 update the hub.';
    return;
  }
  try {
    liveKey = await crypto.subtle.importKey(
      'raw', hexBytes(m.live_key), 'AES-GCM', false, ['encrypt', 'decrypt']);
  } catch (e) { st.textContent = 'live key refused: ' + e; return; }
  ourSalt = crypto.getRandomValues(new Uint8Array(4));
  started = true;
  $('ctl').hidden = false;
  $('stop').hidden = false;
  $('livepanel').hidden = false;
  $('chat').hidden = false;
  $('livereset').addEventListener('click', () => {
    for (const s of liveSrc.values()) { s.target = 2880; s.bloomed = false; }
    drawLive();
  });
  ws.send(JSON.stringify({ type: 'live_salt', salt: Array.from(ourSalt) }));
  if (m.live_tape) {
    tapeClaim = m.live_tape;
    // provisional: our clock stands in until the first pong refines it
    tapeAnchor = { u: Date.now() / 1000, p: Date.now() };
    ws.send(JSON.stringify({
      type: 'tape_open', session: tapeClaim.session, token: tapeClaim.token }));
    tapeTimer ??= setInterval(tapeFlush, 3000);
  }
  st.textContent = 'in the fold as ' + NAME + (TONE ? ' [test tone]' : '') +
    (tapeClaim ? ' \u2014 live, a tape is kept, expect ~60 ms'
               : ' \u2014 live, nothing recorded, expect ~60 ms');
  netTimer ??= setInterval(pumpNet, 5000);
  drawLive();
  try { startCapture(); } catch (e) { micDenied(e); }
}

// --- out: mic FIFO -> 20 ms opus frames -> sealed packets, chain-ordered
function liveFifoPush(chunk) {
  if (!liveKey) return;
  const nf = new Float32Array(liveFifo.length + chunk.length);
  nf.set(liveFifo); nf.set(chunk, liveFifo.length);
  liveFifo = nf;
  let off = 0;
  while (liveFifo.length - off >= 960) {
    const frame = liveFifo.subarray(off, off + 960);
    off += 960;
    let opus;
    try { jam.setBitrate(bitrate); opus = jam.liveEncode(frame); }
    catch (e) { console.warn('live encode', e); continue; }
    if (tapeOn && tapeLog.length < 1500)
      tapeLog.push({ h: tapeNowMs(), o: new Uint8Array(opus) });
    liveChain = liveChain.then(() => liveSend(opus));
  }
  liveFifo = liveFifo.slice(off);
}

// --- rehearsal tape: JTP1 chunks over the same socket (never relayed)
function tapeChunk(recs) {
  let n = 8;
  for (const r of recs) n += 10 + r.o.length;
  const b = new Uint8Array(n);
  b.set([0x4a, 0x54, 0x50, 0x31], 0); // "JTP1"
  const dv = new DataView(b.buffer);
  dv.setUint16(4, recs.length, false);
  let p = 6;
  for (const r of recs) {
    dv.setBigUint64(p, BigInt(r.h), false);
    dv.setUint16(p + 8, r.o.length, false);
    b.set(r.o, p + 10);
    p += 10 + r.o.length;
  }
  return b.buffer;
}

function tapeFlush() {
  if (!tapeOn || !tapeLog.length || !ws || ws.readyState !== 1) return;
  while (tapeLog.length) ws.send(tapeChunk(tapeLog.splice(0, 480)));
}

function tapeReady() {
  tapeOn = true;
  if (document.getElementById('rectag')) return;
  const b = document.createElement('span');
  b.id = 'rectag';
  b.textContent = 'REC';
  b.style.cssText = 'background:#e5484d;color:#fff;font-weight:700;' +
    'padding:1px 7px;border-radius:6px;margin-right:6px';
  st.parentNode.insertBefore(b, st);
}

function tapeRefused(why) {
  tapeClaim = null;
  tapeOn = false;
  tapeLog = [];
  console.warn('tape:', why);
}

// tiny hook for tools/tape_e2e.py (and nothing else): report the lane,
// or push synthetic tone frames through the real encoder + upload path
window.jamTape = {
  on: () => tapeOn,
  anchor: () => JSON.stringify(tapeAnchor),
  push: (n, step) => {
    if (!tapeOn) return 'not-ready';
    jam.setBitrate(bitrate);
    for (let i = 0; i < n; i++) {
      const f = new Float32Array(960);
      for (let k = 0; k < 960; k++)
        f[k] = 0.4 * Math.sin(2 * Math.PI * 440 * k / 48000);
      const o = jam.liveEncode(f);
      tapeLog.push({ h: tapeNowMs() + (i + 1) * step, o: new Uint8Array(o) });
    }
    tapeFlush();
    return 'sent';
  },
};

async function liveSend(payload) {
  if (!ws || ws.readyState !== 1) return;
  const hdr = new Uint8Array(13);
  hdr[0] = 1;
  hdr.set(ourSalt, 1);
  new DataView(hdr.buffer).setBigUint64(5, ++liveSeq, false);
  try {
    const ct = await crypto.subtle.encrypt(
      { name: 'AES-GCM', iv: hdr.subarray(1, 13), additionalData: hdr },
      liveKey, payload);
    const out = new Uint8Array(13 + ct.byteLength);
    out.set(hdr); out.set(new Uint8Array(ct), 13);
    ws.send(out.buffer);
    liveSent++;
  } catch (e) { console.warn('live seal', e); }
}

// --- in: open, replay-guard, decode, ring
async function liveIn(pkt) {
  if (!liveKey || pkt.length < 29 || pkt[0] !== 1) return;
  const key = saltKey(pkt.subarray(1, 5));
  if (key === saltKey(ourSalt) && !checking) return; // fold is not a monitor
  const dv = new DataView(pkt.buffer, pkt.byteOffset, pkt.byteLength);
  const seq = dv.getBigUint64(5, false);
  const own = key === saltKey(ourSalt);
  const s = liveSrc.get(key) || liveAdd(key);
  if (own && s.name !== 'you') {
    s.name = 'you'; // appears in drawLive while the check runs
    echoSrc = s;
  }
  // replay window, same shape as jamjar_live::Opener
  if (s.newest < 0n || seq > s.newest) {
    const shift = s.newest < 0n ? 1 : Number(seq - s.newest);
    s.seen = shift >= 128 ? 1n : (s.seen << BigInt(shift)) | 1n;
    s.newest = seq;
  } else {
    const back = Number(s.newest - seq);
    if (back >= 128 || ((s.seen >> BigInt(back)) & 1n)) return;
    s.seen |= 1n << BigInt(back);
  }
  let plain;
  try {
    plain = await crypto.subtle.decrypt(
      { name: 'AES-GCM', iv: pkt.subarray(1, 13),
        additionalData: pkt.subarray(0, 13) },
      liveKey, pkt.subarray(13));
  } catch (e) { s.bad = (s.bad || 0) + 1; return; }
  if (!plain.byteLength) return; // keepalive hello
  let pcm;
  try { pcm = jam.liveDecode(new Uint8Array(plain)); }
  catch (e) { return; }
  livePushPcm(s, pcm);
  liveHeard++;
}

function liveAdd(key) {
  const s = { key, name: '', chanName: null,
    ring: new Float32Array(48000), w: 0, r: 0,
    target: 2880, minStart: 480, drops: 0, bloomed: false, blooming: false,
    jit: 0, lastIn: 0, newest: -1n, seen: 0n, bad: 0, node: null };
  const sp = ctx.createScriptProcessor(2048, 0, 1);
  sp.onaudioprocess = (e) => liveDrain(s, e);
  sp.connect(master); // until the roster names it: direct, muted-ish path
  s.node = sp;
  liveSrc.set(key, s);
  return s;
}

function livePushPcm(s, pcm) {
  const now = performance.now();
  if (s.lastIn) s.jit = s.jit * 0.9 + Math.abs(now - s.lastIn - 20) * 0.1;
  s.lastIn = now;
  const cap = s.ring.length;
  for (let i = 0; i < pcm.length; i++) s.ring[(s.w + i) % cap] = pcm[i];
  s.w += pcm.length;
  if (s.w - s.r > cap) { s.r = s.w - cap; s.drops++; }
}

function liveDrain(s, e) {
  const out = e.outputBuffer.getChannelData(0);
  const cap = s.ring.length;
  if (s.lastIn && performance.now() - s.lastIn > 1000) { s.r = s.w; } // stale
  let fill = s.w - s.r;
  if (fill < s.minStart) {
    out.fill(0);
    // starving while frames still land: grow the fold buffer, never stutter
    if (fill > 0 && !s.blooming && s.target < cap - 960) {
      s.blooming = true;
      s.target += 960;
      s.bloomed = true;
    }
    return;
  }
  s.blooming = false;
  const n = Math.min(out.length, fill);
  for (let i = 0; i < n; i++) out[i] = s.ring[(s.r + i) % cap];
  out.fill(0, n);
  s.r += n;
}

function liveRoster(peers) {
  const names = new Map((peers || []).map((p) => [saltKey(p.salt), p.name]));
  for (const [key, s] of liveSrc) {
    if (key === saltKey(ourSalt) && checking) continue; // soundcheck echo
    if (!names.has(key)) {
      try { s.node.disconnect(); } catch (e) {}
      liveSrc.delete(key);
    }
  }
  for (const [key, name] of names) {
    if (name === NAME) continue;
    const s = liveSrc.get(key) || liveAdd(key);
    s.name = name;
    if (s.chanName !== name) {
      const c = chanFor(name); // mixer row (vol/pan/mute) per fold source
      try { s.node.disconnect(); } catch (e) {}
      s.node.connect(c.gain);
      s.chanName = name;
    }
  }
  drawLive();
}

function liveStats() {
  if (!ws || ws.readyState !== 1) return;
  const drops = [...liveSrc.values()].reduce((a, s) => a + s.drops, 0);
  // live counts are FRAMES (20 ms), not grid intervals: the hub board is
  // display-only here
  ws.send(JSON.stringify({ type: 'stats', sent: liveSent, heard: liveHeard,
    dropouts: drops, rtt_ms: rttMs }));
  ws.send(JSON.stringify({ type: 'ping', t0: Date.now() / 1000 }));
  setTimeout(pumpRtt, 400);
  drawLive();
}

function drawLive() {
  const parts = [];
  let bloom = false;
  for (const s of liveSrc.values()) {
    if (!s.name) continue;
    const fill = Math.round((s.w - s.r) / 48);
    const net = rttMs ? Math.round(rttMs / 2) : 0;
    parts.push('<span>' + esc(s.name) + ' \u00b7 buf ' + fill +
      ' ms \u00b7 net ~' + net + ' ms' +
      (s.jit > 1 ? ' \u00b7 jit ' + Math.round(s.jit) + ' ms' : '') + '</span>');
    if (s.bloomed) bloom = true;
  }
  $('livenet').innerHTML = parts.length
    ? parts.join('  \u00b7  ') : 'waiting for the first fold\u2026';
  $('livereset').hidden = !bloom;
}

// ---- room chat: transient text, the hub rewrites names (no spoofing) ----
function chatAdd(from, text, mine) {
  $('chat').hidden = false;
  const line = document.createElement('div');
  line.className = 'cline' + (mine ? ' me' : '');
  const a = document.createElement('b');
  a.textContent = from + ': ';
  line.append(a, document.createTextNode(text));
  $('chatlog').append(line);
  $('chatlog').scrollTop = $('chatlog').scrollHeight;
}
let lastSent = { text: '', at: 0 };
function chatSend() {
  const v = $('chatin').value.trim();
  if (!v || !ws || ws.readyState !== 1) return;
  ws.send(JSON.stringify({ type: 'chat', text: v }));
  lastSent = { text: v, at: Date.now() }; // swallow our own relay echo
  chatAdd(NAME, v, true);
  $('chatin').value = '';
}
const _chatAdd = chatAdd;
chatAdd = function (from, text, mine) {
  // the hub always rewrites `from` to the authenticated name: a local echo
  // and the relay echo are the same line - show it once, but NEVER eat a
  // genuine repeat ("more!", "more!") from anyone
  if (!mine && from === NAME && text === lastSent.text &&
      Date.now() - lastSent.at < 3000) {
    lastSent.at = 0;
    return;
  }
  _chatAdd(from, text, mine);
};

// ---- shared tape deck: any member fires, the host console loads ----
let deckSlots = [];
function deckState(slots, playing) {
  deckSlots = slots || [];
  const bar = $('deck');
  if (!deckSlots.some((s) => s)) { bar.hidden = true; return; }
  bar.hidden = false;
  bar.innerHTML = '<b>deck</b> ';
  deckSlots.forEach((s, i) => {
    if (!s) return;
    // hub labels are plain strings ("slot 1 (2.0s)"); the console board
    // uses {label} objects - accept both
    const nm = typeof s === 'string'
      ? s.replace(/^slot \d+ /, '')
      : (s.label || 'slot');
    const b = document.createElement('button');
    b.className = 'deckb' + (playing === i ? ' on' : '');
    b.textContent = (i + 1) + ' ' + nm;
    b.onclick = () => deckFire(i);
    bar.append(b);
  });
  if (playing !== 255) {
    const stp = document.createElement('button');
    stp.className = 'deckb stop';
    stp.textContent = 'stop (0)';
    stp.onclick = () => deckFire(255);
    bar.append(stp);
  }
}
function deckFire(slot) {
  if (ws && ws.readyState === 1)
    ws.send(JSON.stringify({ type: 'deck_play', slot }));
}

// ---- soundcheck: hear exactly what the room hears ----
let checking = false, checkTimer = 0;
function toggleCheck() {
  if (!ws || ws.readyState !== 1) return;
  checking = !checking;
  $('chk').textContent = checking ? 'listening to yourself\u2026' : 'hear myself (8 s)';
  if (MODE === 'jam') {
    ws.send(JSON.stringify({ type: 'live_echo', on: checking }));
  }
  clearTimeout(checkTimer);
  if (checking) {
    checkTimer = setTimeout(() => { if (checking) toggleCheck(); }, 8000);
  } else if (echoSrc) {
    try { echoSrc.node.disconnect(); } catch (e) {}
    liveSrc.delete(echoSrc.key);
    echoSrc = null;
  }
}
let echoSrc = null;

// ---- pre-flight: ping the hub over a throwaway socket before joining ----
function preflight(btn) {
  btn.disabled = true;
  btn.textContent = 'testing\u2026';
  const done = (txt, col) => {
    btn.disabled = false;
    btn.textContent = 'test my line';
    st.textContent = txt;
    st.style.color = col;
    setTimeout(() => { st.style.color = ''; }, 4000);
  };
  let sock;
  try { sock = new WebSocket(wsUrl()); } catch (e) { return done('bad hub url', '#ff7b72'); }
  sock.binaryType = 'arraybuffer';
  const t = [];
  let seq = 0;
  const send = () => sock.send(JSON.stringify({ type: 'ping', t0: Date.now() / 1000 }));
  const timer = setTimeout(() => { try { sock.close(); } catch (e) {} done(t.length ? verdict(t) : 'hub does not answer pings', t.length ? '' : '#ff7b72'); }, 6000);
  sock.onopen = send;
  sock.onmessage = (ev) => {
    try {
      const m = JSON.parse(ev.data);
      if (m.type === 'pong') {
        const rtt = (Date.now() / 1000 - m.t0) * 1000;
        t.push(rtt);
        if (t.length < 4) setTimeout(send, 220);
        else { clearTimeout(timer); try { sock.close(); } catch (e) {} done(verdict(t), ''); }
      }
    } catch (e) {}
  };
  sock.onerror = () => { clearTimeout(timer); done('hub unreachable from this browser', '#ff7b72'); };
}
function verdict(t) {
  const avg = t.reduce((a, b) => a + b, 0) / t.length;
  const jit = Math.max(...t.map((x) => Math.abs(x - avg)));
  const col = avg < 80 ? 'fine for live jams' : avg < 250 ? 'live works; grid is safer' : 'use grid mode (live will fight you)';
  return 'hub line: ' + avg.toFixed(0) + ' ms (jitter ' + jit.toFixed(0) + ' ms) - ' + col;
}

// ---- keyboard: bandmates never touch the mouse mid-take ----
document.addEventListener('keydown', (e) => {
  if (e.target && /INPUT|TEXTAREA/.test(e.target.tagName)) {
    if (e.target.id === 'chatin' && e.key === 'Enter') { e.preventDefault(); chatSend(); }
    return; // typing beats hotkeys, always
  }
  if (!started) return;
  if (e.key >= '1' && e.key <= '6') deckFire(+e.key - 1);
  else if (e.key === '0') deckFire(255);
  else if (e.key === 'c' || e.key === 'C') $('chatin').focus();
  else if (e.key === 'm' || e.key === 'M') { micMute = !micMute; $('micmute').textContent = micMute ? 'mic: MUTED (m)' : 'mic: live (m)'; }
});
let micMute = false;

// mode picker: the whole entry is two big cards, no jargon, one tap each
const PICK = $('pick'), PICKH = $('pickhint');
function pickMode(m) {
  wantLive = m !== 'record';
  $('mJam').classList.toggle('sel', wantLive);
  $('mRec').classList.toggle('sel', !wantLive);
  $('go').textContent = wantLive ? '🎸 Join and jam live' : '🎙 Join and record';
  PICK.dataset.chosen = '1';
}
if (MODEQ === 'jam' || MODEQ === 'record') pickMode(MODEQ);
fetch('/api/state').then(r => (r.ok ? r.json() : null)).then(st => {
  const mode = (st && st.mode) || 'both';
  if (mode === 'both') {
    if (!PICK.dataset.chosen) { PICK.hidden = false; PICKH.hidden = false; }
  } else {
    wantLive = mode === 'jam';
    $('go').textContent = mode === 'jam' ? '🎸 Join and jam live' : '🎙 Join and record';
  }
}).catch(() => {
  if (!PICK.dataset.chosen) { PICK.hidden = false; PICKH.hidden = false; }
});
$('mJam').addEventListener('click', () => pickMode('jam'));
$('mRec').addEventListener('click', () => pickMode('record'));

$('go').addEventListener('click', join);
$('pre').addEventListener('click', (e) => preflight(e.target));
$('chatsend').addEventListener('click', chatSend);
$('chk').addEventListener('click', toggleCheck);
$('micmute').addEventListener('click', () => {
  micMute = !micMute;
  $('micmute').textContent = micMute ? 'mic: MUTED (m)' : 'mic: live (m)';
});
$('stop').addEventListener('click', () => {
  closed = true;
  started = false; // parks tick() and pumpNet() until a rejoin
  // retire the tickers too (audit M4): a rejoin re-arms exactly one of each
  clearInterval(tickTimer); tickTimer = null;
  clearInterval(netTimer); netTimer = null;
  clearInterval(tapeTimer); tapeTimer = null;
  try { ws.close(); } catch (e) {}
  // the browser shows the tab's mic indicator while the TRACKS live, and
  // closing the AudioContext does not stop them - end them explicitly
  if (capStream) { capStream.getTracks().forEach((t) => t.stop()); capStream = null; }
  try { ctx.close(); } catch (e) {}
  $('stop').hidden = true;
  $('ctl').hidden = true;
  $('livepanel').hidden = true;
  $('go').disabled = false; // rejoin is a click away
  st.textContent = 'left the session';
});

// QA hook (tools/ lanes): the mic release is otherwise invisible to the
// console, because this file runs as a module.
window.jamDiag = () => ({
  started,
  closed,
  tracks: capStream ? capStream.getTracks().map((t) => t.readyState) : [],
});
