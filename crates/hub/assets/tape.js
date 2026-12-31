'use strict';
/* the tape — post-session review. Real stems, real grid, no fakery:
   presence per take comes from /api/session/<name> (stem files on disk),
   audio is the actual interval WAVs scheduled on the session's own grid. */
const SESSION = decodeURIComponent(location.pathname.replace(/^\/tape\//, '').replace(/\/$/, ''));
// private hub: the page was opened with ?t=<key> — pass it to the data fetches
const T = new URLSearchParams(location.search).get('t') || '';
const tq = (sep) => T ? sep + 't=' + encodeURIComponent(T) : '';
const $ = (id) => document.getElementById(id);
// one charset on every JS surface (audit L7): attribute-safe incl. backtick
const esc = (s) => String(s).replace(/[<>&"'`]/g, c => ({'<':'&lt;','>':'&gt;','&':'&amp;','"':'&quot;',"'":'&#39;','`':'&#96;'}[c]));
const hueOf = n => { let h = 0; for (const c of n) h = (h * 31 + c.charCodeAt(0)) % 360; return h };
const fmtSize = b => b > 1048576 ? (b / 1048576).toFixed(1) + ' MB' : Math.round(b / 1024) + ' KB';
const fmtDur = s => `${Math.floor(s / 60)}:${String(Math.floor(s % 60)).padStart(2, '0')}`;

let S = { sess: null, iv: 2.4, take: 0, playing: false };
const mix = {};          // name -> {gain, mute, solo}
let spotlight = null;
let notes = [];

/* ---------- audio ---------- */
let AC = null, masterG = null, nodes = {}, bufCache = new Map();
let sched = null, nextTake = 0, nextTime = 0, activeSrcs = [], gen = 0;
function audio() {
  if (AC) return AC;
  AC = new (window.AudioContext || window.webkitAudioContext)();
  masterG = AC.createGain(); masterG.gain.value = 0.85; masterG.connect(AC.destination);
  for (const p of S.sess.players) {
    const g = AC.createGain();
    const an = AC.createAnalyser(); an.fftSize = 512;
    g.connect(an); an.connect(masterG);
    nodes[p.name] = { g, an, data: new Uint8Array(an.fftSize) };
  }
  return AC;
}
function buffer(player, take) {
  const key = player + ':' + take;
  let b = bufCache.get(key);
  if (!b) {
    b = fetch(`/api/session/${encodeURIComponent(SESSION)}${tq('?')}/wav/${encodeURIComponent(player)}/${take}`)
      .then(r => r.ok ? r.arrayBuffer() : null)
      .then(ab => ab ? AC.decodeAudioData(ab) : null)
      .catch(() => null);
    bufCache.set(key, b);
  }
  return b;
}
function present(name, take) {
  return (mix[name].runs || []).some(([a, l]) => take >= a && take < a + l);
}
function applyGain() {
  if (!AC) return;
  const anySolo = S.sess.players.some(p => mix[p.name].solo);
  for (const p of S.sess.players) {
    const m = mix[p.name]; let g = m.mute ? 0 : m.gain;
    if (anySolo && !m.solo) g = 0;
    if (spotlight && spotlight !== p.name) g *= 0.22;
    nodes[p.name].g.gain.setTargetAtTime(g, AC.currentTime, 0.03);
  }
}
async function scheduleTake(k, at) {
  const g = gen;   // normal lookahead moves nextTime forward, so staleness
                   // must be judged by a seek/stop epoch, not by nextTime
  const srcs = [];
  for (const p of S.sess.players) {
    if (!present(p.name, k)) continue;
    const buf = await buffer(p.name, k);
    if (!buf || !S.playing || g !== gen) return;  // seeked or stopped meanwhile
    const src = AC.createBufferSource();
    src.buffer = buf; src.connect(nodes[p.name].g);
    src.start(Math.max(at, AC.currentTime));
    srcs.push(src);
  }
  activeSrcs.push(...srcs);  // cleared wholesale by stop()/seek(); sources are tiny
}
function tick() {
  if (!AC || !S.playing) return;
  while (nextTime < AC.currentTime + 0.6) {
    if (nextTake >= S.sess.intervals) { stop(); return; }
    scheduleTake(nextTake, nextTime);
    nextTake++; nextTime += S.iv;
  }
}
function play() {
  audio(); if (AC.state === 'suspended') AC.resume();
  applyGain();
  gen++;   // cancel any in-flight schedules from a previous run
  S.playing = true; nextTake = S.take; nextTime = AC.currentTime + 0.1;
  clearInterval(sched); sched = setInterval(tick, 120); tick();
  $('play').textContent = '\u2016';  // U+2016 not U+23F8: no emoji font, no tofu
  update();
}
function stop() {
  S.playing = false; clearInterval(sched); gen++;
  for (const s of activeSrcs) { try { s.stop(); } catch (e) {} }
  activeSrcs = [];
  $('play').textContent = '\u25b6';
  update();
}
function seek(t) {
  S.take = Math.min(Math.max(0, t), S.sess.intervals - 1);
  if (S.playing) {
    gen++;   // drop schedules in flight before the new position
    for (const s of activeSrcs) { try { s.stop(); } catch (e) {} }
    activeSrcs = [];
    nextTake = S.take; nextTime = AC.currentTime + 0.08; tick();
  }
  update();
}
function update() {
  if (S.playing && AC) S.take = Math.min(S.sess.intervals - 1,
    Math.max(0, Math.floor((AC.currentTime - nextTime) / S.iv) + nextTake));
  $('pos').textContent = `take ${S.take + 1} / ${S.sess.intervals}`;
  $('clock').textContent = `${fmtDur(S.take * S.iv)} · ${S.sess.bpm ?? '?'} BPM`;
  const f = S.sess.intervals ? (S.take / S.sess.intervals) * 21 : 0;
  $('jarfill').setAttribute('height', f); $('jarfill').setAttribute('y', 30 - f);
  draw();
}
function meterLoop() {
  if (AC) for (const p of S.sess.players) {
    const n = nodes[p.name]; n.an.getByteTimeDomainData(n.data);
    let rms = 0;
    for (let i = 0; i < n.data.length; i++) { const v = (n.data[i] - 128) / 128; rms += v * v; }
    rms = Math.sqrt(rms / n.data.length);
    const el = $('mt-' + p.name);
    if (el) el.style.transform = `scaleX(${Math.min(1, rms * 4)})`;
  }
  requestAnimationFrame(meterLoop);
}

/* ---------- timeline ---------- */
const cv = () => $('tl');
function sizeCanvas() {
  const c = cv(), r = c.getBoundingClientRect(), d = devicePixelRatio || 1;
  c.width = r.width * d; c.height = 120 * d;
  c.getContext('2d').setTransform(d, 0, 0, d, 0, 0);
  draw();
}
function draw() {
  const c = cv(); if (!c || !S.sess) return;
  const ctx = c.getContext('2d'), w = c.getBoundingClientRect().width, h = 120;
  const n = Math.max(1, S.sess.intervals), cw = w / n;
  ctx.clearRect(0, 0, w, h); ctx.fillStyle = '#0a0d12'; ctx.fillRect(0, 0, w, h);
  for (let t = 0; t < n; t++) {
    const x = t * cw;
    if (t % 4 === 0) { ctx.fillStyle = '#161b22'; ctx.fillRect(x, 0, 1, h); }
    if (t === S.take && S.playing) { ctx.fillStyle = '#3fb95014'; ctx.fillRect(x, 0, cw, h); }
    let y = h - 14;
    for (const p of S.sess.players) {
      if (!present(p.name, t)) continue;
      ctx.fillStyle = `hsl(${hueOf(p.name)} 62% 58%)`;
      ctx.globalAlpha = 0.85;
      ctx.fillRect(x + 0.6, y, Math.max(cw - 1.2, 1.4), 9);
      ctx.globalAlpha = 1; y -= 12;
    }
  }
  for (const note of notes) {                      // pink pins under the axis
    const x = (Math.min(note.take - 1, n - 1) + 0.5) * cw;
    ctx.fillStyle = '#f778ba';
    ctx.beginPath(); ctx.moveTo(x - 4, h - 2); ctx.lineTo(x + 4, h - 2); ctx.lineTo(x, h - 9);
    ctx.closePath(); ctx.fill();
  }
  const px = (S.take + 0.5) * cw;
  ctx.fillStyle = '#e6edf3'; ctx.fillRect(px - 0.5, 0, 1.4, h - 11);
}
function takeAt(ev) {
  const r = cv().getBoundingClientRect();
  return Math.min(S.sess.intervals - 1, Math.max(0, Math.floor((ev.clientX - r.left) / (r.width / S.sess.intervals))));
}

/* ---------- stems rows ---------- */
function renderStems() {
  const el = $('stems'); el.innerHTML = '';
  for (const p of S.sess.players) {
    const m = mix[p.name];
    const dim = spotlight && spotlight !== p.name;
    const row = document.createElement('div');
    row.className = 'stem' + (spotlight === p.name ? ' spot' : '') + (dim ? ' hidden-row' : '');
    row.innerHTML = `
      <div class="who"><span class="av" style="background:hsl(${hueOf(p.name)} 62% 58%)">${esc(p.name[0].toUpperCase())}</span>
        <div class="n">${esc(p.name)}<span class="r">${p.count} of ${S.sess.intervals} takes</span></div></div>
      <div class="bar"><div class="meter"><i id="mt-${esc(p.name)}" style="background:hsl(${hueOf(p.name)} 62% 58%)"></i></div>
        <input type="range" min="0" max="1.2" step="0.01" value="${m.gain}" data-k="gain" data-p="${esc(p.name)}" aria-label="${esc(p.name)} volume"></div>
      <div class="tools">
        <button class="tb ${m.mute ? 'on' : ''}" data-k="mute" data-p="${esc(p.name)}" aria-pressed="${m.mute}">mute</button>
        <button class="tb ${m.solo ? 'on' : ''}" data-k="solo" data-p="${esc(p.name)}" aria-pressed="${m.solo}">solo</button>
        <button class="tb ${spotlight === p.name ? 'spot-on' : ''}" data-k="spot" data-p="${esc(p.name)}">spotlight</button>
      </div>`;
    el.appendChild(row);
  }
}
function wireStems() {
  const el = $('stems');
  el.addEventListener('input', e => {
    if (e.target.dataset.k === 'gain') { mix[e.target.dataset.p].gain = +e.target.value; applyGain(); }
  });
  el.addEventListener('click', e => {
    const k = e.target.dataset.k, p = e.target.dataset.p;
    if (!k) return;
    if (k === 'mute') mix[p].mute = !mix[p].mute;
    if (k === 'solo') mix[p].solo = !mix[p].solo;
    if (k === 'spot') spotlight = spotlight === p ? null : p;
    renderStems(); applyGain();
  });
}

/* ---------- notes ---------- */
function renderNotes() {
  const el = $('notes');
  const sorted = [...notes].sort((a, b) => a.take - b.take);
  el.innerHTML = sorted.map(x => `
    <div class="note"><span class="av" style="background:hsl(${hueOf(x.by)} 62% 58%)">${esc(x.by[0].toUpperCase())}</span>
      <div class="b"><div class="m">${esc(x.text)}</div>
      <div class="t"><span class="tk" data-tk="${x.take}">take ${x.take}</span> · ${esc(x.by)}</div></div></div>`).join('')
    || `<div style="color:var(--mu);font-size:13px">nothing yet — play a take, you will want to pin something.</div>`;
}
async function pinNote(text, by) {
  const r = await fetch(`/api/session/${encodeURIComponent(SESSION)}/notes`, {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ by, take: S.take + 1, text }),
  });
  const j = await r.json();
  if (j.error) { toast(j.error); return; }
  notes.push({ by, take: S.take + 1, text });
  renderNotes(); draw(); toast(`pinned to take ${S.take + 1}`);
}

/* ---------- poster ---------- */
function drawPoster() {
  const pc = $('poster'), p = pc.getContext('2d'), w = 420;
  p.fillStyle = '#0d1117'; p.fillRect(0, 0, w, w);
  const cx = w / 2, cy = w / 2 - 14, n = S.sess.intervals;
  for (let t = 0; t < n; t++) {
    const who = S.sess.players.filter(pl => present(pl.name, t));
    const rr = 26 + t * (w / 2 - 46) / Math.max(1, n);
    p.beginPath();
    p.arc(cx, cy, rr, -Math.PI / 2 + t * 0.21, -Math.PI / 2 + (t + 0.82) * 0.21);
    p.lineWidth = 6;
    p.globalAlpha = 0.25 + 0.5 * (who.length / Math.max(1, S.sess.players.length));
    p.strokeStyle = who.length ? `hsl(${hueOf(who[who.length - 1].name)} 62% 58%)` : '#30363d';
    p.stroke(); p.globalAlpha = 1;
  }
  p.fillStyle = '#e6edf3'; p.font = '800 24px system-ui'; p.textAlign = 'center';
  p.fillText(SESSION, cx, cy + 4);
  p.fillStyle = '#8b949e'; p.font = '13px system-ui';
  p.fillText(`${n} takes · ${S.sess.bpm ?? '?'} BPM`, cx, cy + 26);
  p.font = '12px system-ui';
  S.sess.players.forEach((pl, i) => {
    p.fillStyle = `hsl(${hueOf(pl.name)} 62% 58%)`;
    p.fillText('● ' + pl.name, cx - 90 + i * 62, w - 24);
  });
}

/* ---------- boot ---------- */
function toast(msg) {
  const t = document.createElement('div'); t.className = 'toast'; t.textContent = msg;
  $('toasts').appendChild(t); setTimeout(() => t.remove(), 2600);
}
async function boot() {
  const r = await fetch(`/api/session/${encodeURIComponent(SESSION)}${tq('?')}`);
  if (!r.ok) { document.body.innerHTML = `<div class="wrap"><h1>no such session</h1>
    <p class="hint">${esc((await r.json().catch(() => ({}))).error || r.status)}</p></div>`; return; }
  S.sess = await r.json();
  if (S.sess.mode === 'live') { renderLive(); return; }
  S.iv = S.sess.interval_seconds || 2.4;
  for (const p of S.sess.players) mix[p.name] = { gain: 0.9, mute: false, solo: false, runs: p.runs };
  notes = S.sess.notes || [];
  const when = S.sess.t0_millis ? new Date(S.sess.t0_millis).toLocaleString() : '';
  $('chips').innerHTML = [
    `<span class="chip"><span class="dot"></span><b>${esc(S.sess.name)}</b>${S.sess.live ? ' <span class="badge">live</span>' : ''}</span>`,
    when ? `<span class="chip">${esc(when)}</span>` : '',
    `<span class="chip">${S.sess.bpm ?? '?'} BPM · ${S.sess.bpi ?? '?'} beats/take (${Math.round(S.iv * 10) / 10}s)</span>`,
    `<span class="chip"><b>${S.sess.intervals}</b> takes · ${fmtSize(S.sess.bytes)}</span>`,
  ].join('');
  $('legend').innerHTML = S.sess.players.map(p =>
    `<span><i style="background:hsl(${hueOf(p.name)} 62% 58%)"></i>${esc(p.name)}</span>`).join('')
    + `<span><i style="background:var(--acc);border-radius:2px;width:3px;height:12px"></i>pinned note</span>`
    + `<span style="color:var(--mu)">who was in the room per take &mdash; read from the stems on disk</span>`;
  const dur = S.sess.intervals * S.iv;
  $('stats').innerHTML = [
    ['takes', `${S.sess.intervals}`],
    ['grid runtime', fmtDur(dur)],
    ['band', `${S.sess.players.length} track${S.sess.players.length === 1 ? '' : 's'}`],
    ['stems on disk', fmtSize(S.sess.bytes)],
    ['notes', `${notes.length}`],
  ].map(([k, v]) => `<div class="stat"><span>${k}</span><b>${v}</b></div>`).join('');
  $('zipbtn').href = `/bundle/${encodeURIComponent(S.sess.name)}`;
  renderStems(); wireStems(); renderNotes(); sizeCanvas(); update(); meterLoop();
  setInterval(() => { if (S.playing) update(); }, 100);
  const c = cv();
  c.addEventListener('click', e => seek(takeAt(e)));
  c.addEventListener('mousemove', e => {
    const t = takeAt(e), r = c.getBoundingClientRect();
    const who = S.sess.players.filter(p => present(p.name, t)).map(p => p.name).join(', ') || 'nobody';
    const nn = notes.filter(x => x.take === t + 1).length;
    $('tip').innerHTML = `<b>take ${t + 1}</b> — ${esc(who)}${nn ? ` · ${nn} note${nn > 1 ? 's' : ''}` : ''}`;
    $('tip').style.left = Math.min(e.clientX - r.left + 12, r.width - 200) + 'px';
    $('tip').style.opacity = 1;
  });
  c.addEventListener('mouseleave', () => $('tip').style.opacity = 0);
  $('notes').addEventListener('click', e => { if (e.target.dataset.tk) seek(+e.target.dataset.tk - 1); });
  $('noteform').addEventListener('submit', async e => {
    e.preventDefault();
    const v = $('noteText').value.trim(); if (!v) return;
    const by = $('noteBy').value.trim() || localStorage.getItem('jjtape-name') || 'guest';
    localStorage.setItem('jjtape-name', by);
    $('noteText').value = '';
    await pinNote(v, by);
  });
  // zipbtn is a plain same-origin link; poster is the only modal opener
  $('posterBtn').addEventListener('click', () => { drawPoster(); $('modal').classList.add('open'); });
  $('closePoster').onclick = () => $('modal').classList.remove('open');
  $('modal').addEventListener('click', e => { if (e.target === $('modal')) $('modal').classList.remove('open'); });
  $('savePoster').onclick = () => {
    const a = document.createElement('a'); a.download = `${SESSION}-poster.png`;
    a.href = $('poster').toDataURL(); a.click();
  };
  addEventListener('resize', sizeCanvas);
}
  $('play').addEventListener('click', () => S.playing ? stop() : play());
  $('master').addEventListener('input', e => {
    if (AC) masterG.gain.setTargetAtTime(+e.target.value, AC.currentTime, 0.02);
  });
addEventListener('keydown', e => {
  if (e.target.tagName === 'INPUT' || !S.sess) return;
  if (S.sess.mode === 'live') return; // live view owns its own audio elements
  if (e.code === 'Space') { e.preventDefault(); S.playing ? stop() : play(); }
  if (e.key === 'ArrowRight') seek(S.take + 1);
  if (e.key === 'ArrowLeft') seek(S.take - 1);
});
/* ---------- live rehearsal tape: one continuous take per member ---------- */
function renderLive() {
  const s = S.sess;
  const when = s.started_millis ? new Date(s.started_millis).toLocaleString() : '';
  const row = (p) => `
    <div style="display:flex;align-items:center;gap:12px;margin:12px 0">
      <span style="width:34px;height:34px;border-radius:50%;flex:none;
        background:hsl(${hueOf(p.name)} 62% 58%);display:inline-flex;align-items:center;
        justify-content:center;font-weight:700;color:#10131a">${esc(p.name[0].toUpperCase())}</span>
      <div style="min-width:130px"><b>${esc(p.name)}</b>
        <div style="color:var(--mu,#8b949e);font-size:12px">${fmtDur(p.seconds)} \u00b7 ${fmtSize(p.bytes)}</div></div>
      <audio controls preload="none" style="flex:1"
        src="/api/session/${encodeURIComponent(s.name)}/wav/${encodeURIComponent(p.name)}/tape"></audio>
      <a href="/api/session/${encodeURIComponent(s.name)}/wav/${encodeURIComponent(p.name)}/tape"
         download="${esc(p.name)}-tape.wav" style="white-space:nowrap">save</a>
    </div>`;
  document.body.innerHTML = `
    <div style="max-width:780px;margin:0 auto;padding:26px 16px;color:var(--fg,#e6edf3)">
      <h1 style="display:flex;align-items:center;gap:10px;font-size:22px">jamjar rehearsal tape
        <span style="background:#e5484d;color:#fff;font-size:11px;font-weight:700;
          padding:3px 9px;border-radius:7px">REC \u00b7 LIVE</span></h1>
      <p style="color:var(--mu,#8b949e)">one continuous recording per member, laid onto the hub's
      clock at 20&nbsp;ms resolution. Alignment is rehearsal-grade \u2014 gaps are silence, never
      shifted. Row by row is great for review; for mixing, download the bundle (stems + mixdown).</p>
      ${s.players.map(row).join('')}
      <p style="margin-top:24px;display:flex;gap:14px;align-items:center">
        <a href="/bundle/${encodeURIComponent(s.name)}"
           style="background:#5b8def;color:#fff;padding:9px 16px;border-radius:9px;text-decoration:none">download bundle (.zip)</a>
        <span style="color:var(--mu,#8b949e)">${when ? esc(when) + ' \u00b7 ' : ''}${s.players.length} track${s.players.length === 1 ? '' : 's'} \u00b7 ${fmtDur(s.seconds || 0)} \u00b7 ${fmtSize(s.bytes || 0)}</span>
      </p>
      <p><a href="/" style="color:var(--mu,#8b949e)">back to the hub</a></p>
    </div>`;
}

boot();
