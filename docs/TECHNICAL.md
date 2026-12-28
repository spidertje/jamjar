# jamjar — how it works, and why

Audience: whoever wants to understand, extend, or debug jamjar. If you just
want to play music with friends, read the [user guide](USER-GUIDE.md)
instead.

---

## 1. The problem, honestly

Jamming over the internet fails when you try to make it *feel local*: even
40 ms of round trip means you can't play together, and no amount of tuning
beats the speed of light. NINJAM figured this out decades ago — **stop
fighting latency, quantize to music instead**.

jamjar splits the timeline into fixed **intervals** (default: 1 bar).
Everyone plays *through* the current interval and hears everyone else's
**previous** one over a shared click:

![grid timing](img/grid-timing.svg)

Consequences that make the whole design work:

* **Latency is irrelevant** (within absurd bounds): you always hear exactly
  one interval back, whether your ping is 5 ms or 300 ms.
* **Stems align by construction.** Each player's interval *N* is recorded as
  a fixed-length slot. Nothing can drift, because a slot's position on the
  grid is computed, not measured. A missed interval is **silence**, never a
  left-shift — so a player who drops out leaves a perfect hole in their stem
  while everyone else stays locked.
* The price: you never hear anyone live, only one bar behind. For
  rhythm-conscious ensemble playing that is a fair trade — and headphones
  plus the shared click make it feel natural after a minute.

## 2. Architecture at a glance

![architecture](img/architecture.svg)

```
crates/engine   grid math · codec · frame protocol · stems · click   (pure, no I/O)
crates/hub      tokio WebSocket room: relay + record + auth + dashboard
crates/client   standalone app (cpal audio I/O)
crates/plugin   CLAP plugin (REAPER)  ──┐ two thin wrappers around
crates/au       AUv2 (GarageBand/Logic)─┘ ONE shared session core
crates/sim      headless sine-player for integration gates
```

The engine crate is deliberately I/O-free: every number that decides *when
audio happens* lives there, unit-tested, and can't be "fixed" by
wall-clock improvisation in a wrapper.

## 3. The grid: one authority, locked numbers

The hub owns timing and publishes it in its welcome message:

| quantity | value | why |
|---|---|---|
| `t0_millis` | hub wall-clock of grid origin | every absolute interval number derives from it |
| `bpm` × `bpi` | e.g. 120 × 4 beats-per-interval | one interval = one bar by default |
| sample rate | **always 48 000 Hz** | see below |

**Why 48 kHz on the wire, forever?** Every stem must mix against every other
stem, so *one* rate has to win. 48 kHz is the common multiple of real-world
practice (44.1 hosts upsample trivially; 96 kHz hosts downsample trivially),
it's the video standard, and it keeps the math (frames-per-interval) exact.
Clients that insist on 44.1 kHz locally are fine — the resampling happens
**inside the client**, never on the wire (section 6).

Grid math is integer-first: `frames_per_interval = bpm→seconds × 48000`,
interval number = `(hub_frame) / frames_per_interval`. No floats in the
clock path.

## 4. Clock sync: monotonic, never re-read per block

A naive design reads "current hub time" every audio block. One NTP step and
the grid jumps mid-jam. So jamjar does what PTP-ish systems do:

1. On connect the client pings N times; each pong carries the four
   timestamps `(t0,t1,t2,t3)`; low-RTT samples (`delay < 20 ms`) give the
   offset between client clock and hub clock.
2. The client then snapshots a pair **once**: `(Instant::now(),
   unix_secs() + offset)`. Grid position for the rest of the session =
   `anchor + elapsed`. `Instant` cannot step backwards or jump — the grid
   mathematically cannot glitch, worst case it drifts a hair (which pongs
   keep correcting by *re-anchoring the pair*, not by yanking audio).
3. Hub time never appears in an audio-rate code path — only the frame
   counter derived from the monotonic pair.

This one invariant killed two whole bug classes (grid jumps, click phase
wandering) during development.

## 5. Wire protocol

Two message families on one WebSocket:

* **Control: JSON** (`Msg` in `engine::proto`) — hello/welcome, bye, kick,
  ping/pong, interval *metadata*. PCM never appears in JSON.
* **Audio: binary frames** (`engine::frame`) — magic, version, kind,
  absolute interval number, player name, Opus payload. A hub-side parser
  rejects unknown kinds and payloads over a hard cap (4 MiB), so a hostile
  client can neither desync the room nor exhaust memory.

Audio is **Opus, mono, music application** — mono because each player is
one stem. The default **96 kbps** is transparent for most instruments and
keeps a 2-second interval around 24 KB (a bar fits in one TCP burst even
on mobile uplink); `--bitrate` (kbps 16–256, env `JAMJAR_BITRATE`) retunes
the whole band at once: the hub broadcasts the rate in `welcome` and every
client — native and browser — re-pins its encoder to it.

Every upload carries its **absolute interval number**. A late packet doesn't
"stall the room"; it just means the receiver renders silence for that slot
and counts a dropout. Reordering is impossible to be harmful for the same
reason.

The audibility rule falls out of capture physics and is identical in every
client: the audio of interval *n* is finished being captured **at**
boundary *n+1*, so it can only be heard **during window n+1** (the native
client mixes the previous interval into the current render; jam.js
schedules `at = t0 + (n+1)·iv`). Scheduling at boundary *n* — which an
early reading of the grid tempts you into — drops every single arrival.

JSON control also carries the room's **network story**: every few seconds
a client sends `stats` {sent, heard, dropouts, rtt_ms}; the hub stores the
latest card per player and fans out `room_stats` (also visible in
`/api/state` as `net`), so latency and dropouts are something the band
sees, not something it suspects.

## 6. The client core: capture, render, bridge

This is the loop every player runs (identically in CLAP, AU, standalone,
and the sim):

![audio path](img/audio-path.svg)

**Capture (upload).** Jamjar's "input" is defined per host: in a DAW it is
whatever the plugin's track receives (mic, interface line/instrument, even
a software instrument — the plugin owns no device); the standalone client
opens the OS default input, or the device matched by `--in <substring>`
(case-insensitive, hard error on no-match). All input channels are summed
to mono (f32 and f64 host buffers both handled), then pushed
through the TX resampler into a 48 kHz ring buffer. When the grid clock
crosses an interval boundary the slot is sealed, Opus-encoded, and sent with
its absolute number. Capture boundaries **always stay on the hub grid**,
whatever the DAW does — that's what makes stems mix-align.

**Render (download).** The output buffer for interval *N* is the mix of
everyone else's interval *N−1* (Opus-decoded, summed, scaled by the Others
level) **plus** the click. The click is rendered with its downbeat (1500 Hz)
exactly on the interval edge and ticks (1000 Hz) on beats, so a click in a
stem is usable by a human editing later.

**Anchoring, and why re-anchoring is edge-triggered.** In a DAW the click
must start on a *bar line of the transport*, not mid-bar. On the first
playing block the plugin computes the wait to the next host bar
(`anchor_to_host`) and shifts its render start so the downbeat lands exactly
there. Re-anchor triggers are *edges only*: transport stop→play, or a bar
position jump > 2 beats (a seek). Continuous position never re-phases
anything — otherwise tiny host jitter would smear the click every block.

**The split rule** (learned painfully): *capture* aligns to the hub grid;
only *render phase* follows the host transport. Anchoring capture to the DAW
made every `others?` lookup miss the hub's interval boundaries and broke
the relay entirely.

**The sample-rate bridge** (`engine::resample`). When the host rate differs
from 48 kHz (GarageBand lives at 44.1), a `rubato` polyphase resampler
(cubic, async, 256-frame chunks) bridges host↔grid in both directions. Two
rules that matter:

1. Feed TX *exactly* `n × 48000/host_rate` frames per callback and carry the
   fractional remainder. An early version added a fixed "+256 frames of
   slack" per block — mathematically that's `(ratio − 1) × n` of extra audio
   per block, which snowballed into ~6 seconds of queue in 12 seconds of
   audio. Exact carry, no mercy buffer.
2. Prime the RX with ~2 chunks of silence, because a chunked producer
   cannot answer a sub-chunk consumer without underrunning.

The bridge is built lazily on the first block after activation, from the
rate the host actually gave (`PluginAudioConfiguration.sample_rate` /
`ProcessSpec.sample_rate`), so one binary handles any project.

## 7. Two formats, one core

`Session` (in `crates/plugin`) holds the network thread, grid state, level
automation, status-file writing — everything except the format shim.
`Session::process_frames(mono_in, out)` is the clap-free audio step
described above; the AU crate (`crates/au`, built on the `manguebyte`
plugin/AUv2 wrapper) calls the exact same method.

| | CLAP (REAPER) | AU (GarageBand/Logic) |
|---|---|---|
| tempo sync | full: re-anchors to host transport (CLAP hosts deliver transport snapshots — REAPER is snapshot-**only**, which is why the plugin reads both event and snapshot paths) | none by design: the hub clock is authority, play to jamjar's click |
| params | Click Level / Others Level (automatable) | same two params |
| sample rates | any (bridge) | any (bridge) |

Why AUv2 and not AUv3: GarageBand compatibility and sandbox-safe shipping
matter more than the newer feature set; the wrapper's GarageBand load was
verified with Apple's own `auval` on real hardware (macOS 15.7).

**Honest limitations of the AU v1:** host tempo does not steer the grid (if
GarageBand's project tempo differs from session bpm, jamjar's click stays
the authority — set your project bpm to the session bpm); no AU event-timed
parameter interpolation (levels apply per block).

## 8. Zero-terminal joining (the actual UX core)

Musicians don't open terminals. The join chain:

![join flow](img/join-flow.svg)

1. Host clicks **New invite** on the dashboard → hub mints a **one-use,
   name-locked, expiring, revocable** invite code and the dashboard shows a
   join URL.
2. Bandmate opens the join page (styled, mobile-friendly) → **Open in
   REAPER** button fires a `jamjar://join?u=…&t=…&n=…` link handled by the
   tiny Jamjar.app installed once via a `curl | sh` line shown on the page.
   GarageBand users use the same link: the app just writes the config and
   exits; they launch GarageBand next.
3. The handler writes `~/.jamjar/config.env` (mode 0600, atomically) and
   launches the DAW.
4. Config layering everywhere: **explicit env ▸ `~/.jamjar/config.env` ▸
   built-in defaults**. Explicit env always wins, so scripted gates are
   unaffected.
5. The hub redeems the invite on join: wrong name → refused; second use →
   refused; expired/revoked → refused with a specific reason in the plugin's
   status file.

Security note: the session key travels only in the invite exchange (never
rendered on the public dashboard pages), invites can't mint other invites,
and the dashboard's host actions require the host key per request (kept in
your browser's localStorage, never in URLs).

The invite machinery as the host sees it:

![host console: unlock state, invite with QR and share buttons](img/hub-console-host.png)

The bandmate's side of the same flow — the join page behind every invite:

![join page](img/hub-join.png)

## 9. Hub internals

* One room per hub process (`bpm/bpi/t0` fixed at start — changing tempo
  mid-jam is a new session, by design: stems from one grid only).
* **Invite notifier (optional):** `--tg-token`/`--tg-chat` (env
  `JAMJAR_TG_TOKEN`/`JAMJAR_TG_CHAT`; `--tg-api` + `JAMJAR_TG_API` for
  tests) POST each new invite — plus a session-open hello — to a Telegram
  chat with `ureq` on a throwaway thread: a slow or dead API can never
  stall the invite response (fire-and-forget; the link is always still on
  the dashboard).  Pushed links point at `--public-url` (or the bind
  address, LAN-only). In the UI: copy / WhatsApp / Telegram share / QR
  (`/qr.js`, vendored MIT qrcode-generator) / native share sheet / email.
* **Invite mailer (optional):** `--mail-key`/`--mail-from` (env
  `JAMJAR_MAIL_KEY`/`JAMJAR_MAIL_FROM`; `--mail-api` + `JAMJAR_MAIL_API`
  override endpoint, default Resend) enables `POST /api/email` (host-key
  gated, rate-guarded, address shape-checked): looks the code up in the
  invite registry, rebuilds the absolute link, and POSTs Resend-shape JSON
  with a bearer key on a helper thread — the handler waits off-executor
  (`spawn_blocking` on an mpsc recv, 12 s cap) so a slow provider cannot
  stall the jam runtime. The UI reports sent/failed inline; sending does
  NOT spend the invite.
* Fan-out is a `tokio::sync::broadcast` channel; a slow consumer gets
  `Lagged` logged and skips intervals rather than backpressuring the room.
* Recording happens **off** the async executor: a dedicated std thread
  consumes an mpsc channel and writes `interval_%09u.wav` per player
  (zero-padded so shell sort == grid sort).
* Player names map to directories, so `valid_name` (1–32 × `[A-Za-z0-9_-]`)
  is enforced server-side; duplicates rejected; room capped at 16.
* Session key comparison is constant-time; supply via `--token` or the
  `JAMJAR_TOKEN` environment; without one the hub prints a loud warning and
  runs on the built-in demo key (LAN only).
* **Backing lane:** `POST /api/backing/upload` (raw WAV ≤ 64 MB, host key
  rides the query since the body is bytes) parses PCM 8/24/32-int and
  float, resamples to 48 kHz mono, and keeps the take in memory. Start
  spawns a task that encodes at the room bitrate and injects
  `frame::build_down(n, "backing", …)` a few ms **after** each grid
  boundary — the same arrival moment a human flush produces, because
  playback is arrival-triggered. The lane writes stems like any player,
  announces join/left, and stops cleanly; the name `backing` is rejected
  at join so nobody can squat on it.
* **Mixer memory:** `GET/POST /api/mix` is the one keyless POST — a jam
  player has no host key but should keep their mix across devices. Per
  name (slug-validated), 8 KB cap, stored as `mix-<name>.json` next to
  the session directories; the browser layers localStorage on top for
  instant recall.
* `--bitrate` is advertised in `welcome` (serde default keeps old clients
  talking: they simply never see the field and encode at their own 96k).

## 10. TLS / playing over the internet

The hub serves `wss://` and HTTPS natively (rustls, ring provider — no
cmake dependency) with `--cert/--key`; clients trust the standard web
roots, so a real Let's Encrypt cert (DNS-01 on OpenWrt, or any VPS) needs
zero client-side ceremony. The full recipe, including the OpenWrt box as
home hub, is [INTERNET.md](INTERNET.md).

## 11. Recording → bundle

The dashboard a session lives in — live room, per-session lengths, mixdown
preview, bundle button:

![host console](img/hub-console-host.png)

`jamjar-pkg <session dir>` turns a finished jam into: per-player stems
(grid-slot placement, gaps preserved as exact silence), a click reference
track, a 16-bit mixdown WAV (textable), and a `jamjar.rpp` that opens in
REAPER with tempo set and every stem at position zero. The hub's dashboard
button builds the same zip on demand. Why silence instead of "shift up":
grid slot *N* always lands at `N × frames_per_interval`, period — the
guarantee everything else in the system leans on.

## 12. Verification: headless live gates, because unit tests lie here

The nasty bugs in this project were timing/state bugs that compile
happily. Every release gate therefore runs the **real binaries against a
real hub, paced in wall-clock**, and *listens* to the output with Goertzel
filters:

* **`jamjar-clapcheck`** — a headless CLAP host that loads the actual
  `.dylib/.so`, feeds a paced 880 Hz guitar tone, automates params, simulates a
  mid-bar seek, then asserts: others audible ≈ 0.20, click downbeat > 400×
  off-beat, mute/restore automation windows, dry leakage ≈ 0. `JJ_SR` runs
  the whole thing at any host rate.
* **`aucheck`** — same idea for the AU via manguebyte's hostless
  `Harness`, wall-clock paced (the hub grid is real time; the harness is
  not, so the driver sleeps). Gates others/click/dry at 44.1k and 48k.
* **`jamjar-sim`** — deterministic sine bandmates so gates need no humans.
* **`auval`** on real macOS + the CI bundle checks (`plutil`, codesign)
  prove the component itself; CI is ubuntu-green on every push (fmt, clippy
  `-D warnings`, 16 test suites) with a macOS job ready for a macOS runner.

Both plugin gates pass at **48 kHz and 44.1 kHz with identical measured
levels** (others 0.20054, downbeat ≈ 0.0375 vs off-beat ≈ 0.0000x), and the
full chain — build, bundle, install, auval, live gate — passed on real
Mac hardware (macOS 15.7, x86_64).

## 13. Failure modes & what the system does

| event | behaviour |
|---|---|
| player disconnects | room keeps going; their slots become silence; hub retries stem writes; plugin writes `disconnected` + reason to `~/.jamjar/status.json` and reconnects with backoff |
| interval arrives late | rendered as silence, `dropouts++` (never a stall or a late stab) |
| NTP step / sleep-wake | monotonic anchor unaffected; grid never jumps |
| host sample rate ≠ 48 kHz | RateBridge engages (log line names both rates) |
| invite reused / expired | refused at join with a specific reason |
| DAW seeks / re-plays | play-edge or bar-jump re-anchor; click re-phases to the next bar |
| hub restart | new grid (`t0`) = new session by design; old stems untouched |

## 14. Where the bodies are buried (known trade-offs)

* The audio callbacks take a mutex and may allocate (Vec scratch); fine for
  desktop hosts at these block sizes, not "hard-RTAAS" — a lock-free
  rework is scoped in `PLAN.md` if anyone pushes sample rates/block sizes
  harder.
* AU v1 doesn't sync host tempo (section 7) — the manguebyte wrapper does
  expose transport properties, so a v2 re-anchor on AU is plausible.
* One room per hub; multi-session means multiple hub processes.
* Stems are WAV float mono; no MIDI/transport track in the bundle yet.

---

*This document describes tip-of-`main` as of 2026-12; the phase-by-phase
history lives in `PLAN.md`.*
