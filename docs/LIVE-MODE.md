# LIVE-MODE — design spike: a low-latency ensemble mode (not built)

Status: **design only.** Nothing here is implemented; jamjar stays
grid-quantised by default. This document exists because the SonoBus/Jamulus
comparison (see the analysis report) asked the obvious question: *everyone
else trades latency down to the tens of milliseconds — when would jamjar
want to, and what would it cost?*

## The three philosophies, one line each

* **Jamulus**: minimise latency (~25–50 ms one hop) by making the server
  mix everything on a fixed small buffer. Musicians hear a *fold*, not
  stems; the network is fought head-on with CBR, tiny packets (12–36 B),
  packet-loss concealment at 35 % and RESTRICTED_LOWDELAY Opus.
* **SonoBus**: hide the network from the transport by giving every
  *listener* a per-peer jitter buffer (0–5000 ms, auto-grow at 15 drops/s)
  on top of P2P UDP. Quality first; latency is whatever you tolerate.
* **jamjar**: quantise the network. Nobody plays "now"; everyone plays
  interval *n*, which is a bar on a shared metronome. Variance becomes
  silence in one slot, never a trainwreck, and the by-product is a
  perfect multitrack. This is the differentiator — it is why bundles exist
  and why a 3G guitarist can sit in.

Quantisation costs exactly one thing: **round-trip feel**. A drummer in
the room with the guitarist needs < ~25 ms; jamjar gives them a bar. For
taking turns, composing riffs, or remote overdubs the grid is strictly
better. For comping live behind a soloist it isn't. Hence: a mode, not a
rewrite.

## What LIVE-MODE would have to be

**Transport: WebTransport (HTTP/3 datagrams) side-by-side with the WS
grid.** QUIC datagrams give unordered, unreliable small messages — what
live monitoring wants — while the existing `JJ` interval frames keep
running untouched on the same hub. Browsers get WebTransport natively
(Chrome/Edge/Safari 18+); Firefox is the known gap (same story as WebMIDI,
and the same answer: fall back to the grid, tell the user why). Rust side
is `quinn`/`wt-edge` behind the existing TLS stack; invite auth reuses the
session key as a header pre-handshake.

**Timing: per-listener delay lines, Jamulus-style fold.** Each sender keeps
the same Opus encoder, drops to 10 ms frames (Opus `SET_SIGNAL` voice +
`SET_COMPLEXITY 10`) and sends datagrams tagged with monotonic sample
position. Receivers hold a **30–80 ms adaptive buffer per source**
(SonoBus's auto-grow insight, *grow-only under damage*, shrink only on
manual reset — mid-jam resyncs are audible). The hub stays dumb: it
forwards datagrams and stamps nothing. Interval recording keeps running
**in parallel** at the coarse grid, so the bundle is still generated even
during a LIVE-MODE jam; a live-mode frame simply also lands in whatever
interval covers its timestamp.

**What must NOT change:** invites, TLS, stems, the click, the mixer UI.
The mixer card gains one badge (LIVE/GRID per player) and a per-source
buffer readout — the network board we shipped is exactly the instrument
this mode needs, which is why it was built first.

## Why it is a spike and not a feature

1. **The hard part is the room, not the wire.** Below ~25 ms you are in
   acoustic-loop territory: monitoring must be headphones-tight and the
   fold mix has to be personally right, or the whole band fights the
   latency instead of playing. That is a UI problem jamjar has not earned
   yet (per-listener mixer: shipped — this is its foundation).
2. **Firefox/WebTransport gap** forks the band into two experiences inside
   one session. Unacceptable until WebTransport is everywhere the invite
   links land.
3. **QUIC on hostile NATs** (the mobile-uplink crowd jamjar exists for) is
   exactly where datagrams die; the mode would be opt-in on the best
   connections only, which inverts the project's promise ("the worst pipe
   joins too") unless the fallback is seamless.

**Recommendation:** build a throwaway quinn↔browser datagram ping/pong
spike (one weekend, `crates/spike-live/`, never shipped) to measure p95
datagram loss and jitter over the real-world links the band uses. Decide
on numbers, not vibes. Until then: the grid, plus the mixer and network
board that make the grid legible — plus the backing lane, which removes
the most common "I need the click-track under me" reason to want LIVE
mode in the first place.

---

## SLICE 1 SHIPPED (this is now fact, not proposal)

The reasoning above predates the decision to just build it. Slice 1 exists:

- **Contract:** `docs/LIVE-WIRE.md` — AES-256-GCM envelopes
  (`V|salt|seq|ct+tag`), key delivered per session in `Welcome.live_key`,
  Opus 48k mono 20 ms CBR, replay window, grow-on-underrun delay lines.
- **Hub:** `--mode jam` — blind relay (never opens audio) over UDP beside
  the WS *and* the WS as binary carrier for browsers; `LiveSalt`/
  `LiveRoster` signalling; salt-bound learned addresses for NAT rebind.
- **Clients that speak LIVE:** the TUI client (`jamjar-client`,
  UDP or `--live-ws` carrier), the egui desktop app (UDP with WS
  fallback; fold panel with per-source buf/jitter and bloom reset;
  `--probe` verifies a jam room headless) and the **hub web UI** —
  the join page
  auto-detects `mode:"jam"` and folds right there in the browser
  (WebCrypto + wasm Opus + delay-line rings), no install, nothing to
  select: the hub's room type *is* the selection.
- **The selector (for humans, not admins):** run the hub with
  `--mode both` and the join page shows two big cards — "Jam live:
  nothing is recorded" and "Record a song: perfectly aligned, saved" —
  one tap each, plain words, nothing to configure. The choice rides
  `Join.live`; the hub still has the last word (`Welcome.mode`), so a
  grid-only or jam-only hub keeps working with a single honest Join
  button. `/api/state` publishes the hub's room mode; `/jam?m=jam` or
  `?m=record` pre-picks for invite links.
- **Invites carry the choice:** on a `both` hub the Telegram push and
  the e-mail body offer both links labeled in plain words — the jam
  link goes straight to the browser fold (tap and play, no setup page),
  the record link keeps the setup lobby with the pick pre-chosen; the
  dashboard invite dialog shows both, copyable. One tap each; the
  invite itself still works exactly once, whichever card is used.
- **Deployed (docker):** the compose file maps `9443/udp` for the fold
  relay and sets `JAMJAR_MODE: both` — without the UDP mapping native
  clients fall back to the WS carrier (works, more jitter), and plain
  `docker run` containers can set `-e JAMJAR_MODE` instead of a flag.
  Mind the TWO ports: the site (dashboard + invite links) is `9444`,
  the audio/WS carrier is `9443` — on a LAN set both
  `JAMJAR_PUBLIC_URL=https://<host>:9444` and
  `JAMJAR_WS_URL=wss://<host>:9443`, or links land on the wrong socket
  ("unable to connect", or the carrier logging `No "Connection: upgrade"`).
  The macOS `jamjar hub` verb defaults to `JJ_MODE=both` too. Native
  clients *ask* for the fold (TUI `--live` / `JAMJAR_LIVE=1`; the
  desktop records unless `JAMJAR_LIVE=1`) — a jam-only room still folds
  everyone, and the desktop's fold panel lights up there unchanged.
- **Measured, passive:** every fold source shows `buf / net ~rtt/2 / jit`
  from the delay line's own numbers; bloom grows the buffer instead of
  stuttering and offers a one-click reset. No probe tones anywhere.
- **What LIVE never does:** record. The grid stays the take-perfect system.

Verified: hub E2E test (`fold_udp_end_to_end`: UDP↔UDP, WS→UDP, UDP→WS,
replay rejected) and two real headless-Chrome members folding tone over
the relay (send → relay → open → decode at ~13 ms arrival jitter). The
speaker-side drain (ScriptProcessor pulling the ring) needs a live audio
device and is the remaining real-hardware check for Mac and Linux. The
desktop fold was verified headless in both directions: two `--probe`
members over the loopback relay saw each other's rows (jit ~9-18 ms,
bloom engaged on the silent-device starve, exactly as designed).
