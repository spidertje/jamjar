# LIVE mode — the low-latency fold

Status: **shipped** (over WS + UDP carriers). The grid stays the flagship;
LIVE is a second room type for when a bar of delay is too much — and the
one thing it will *never* do is record. The transport contract every
client implements is [LIVE-WIRE.md](LIVE-WIRE.md); this document is the
what, the how and the *why this shape*.

## The three philosophies, one line each

* **Jamulus**: minimise latency (~25–50 ms one hop) by making the server
  mix everything on a fixed small buffer. Musicians hear a *fold*, not
  stems; the network is fought head-on with CBR, tiny packets and packet
  loss concealment.
* **SonoBus**: hide the network from the transport by giving every
  *listener* a per-peer jitter buffer (auto-growing under drops) on top of
  P2P UDP. Quality first; latency is whatever you tolerate.
* **jamjar**: quantise the network. Nobody plays "now"; everyone plays
  interval *n* on a shared metronome. Variance becomes silence in one
  slot, never a trainwreck, and the by-product is a perfect multitrack.

Quantisation costs exactly one thing: **round-trip feel**. A drummer in
the room with the guitarist needs < ~25 ms; the grid gives them a bar. For
taking turns, composing riffs, or remote overdubs the grid is strictly
better. For comping live behind a soloist it isn't. Hence: a mode, not a
rewrite — jamjar keeps the grid *and* grew a small Jamulus-style fold
beside it, with the SonoBus insight (grow-only adaptive buffers) inside
it, and jamjar's own non-negotiables around both: end-to-end crypto,
invites, and a hub that can't open or keep your audio.

## What ships

* **Contract** — [LIVE-WIRE.md](LIVE-WIRE.md): AES-256-GCM envelopes
  (`V | salt | seq | ct + tag`), key delivered per session in
  `Welcome.live_key`, Opus 48 kHz mono 20 ms CBR, per-source sequence
  replay windows, grow-on-underrun delay lines.
* **Hub** — `--mode jam` (or `both`): a **blind relay** that never opens
  audio, running over **UDP beside the WS port** *and* the **WebSocket as
  a binary carrier** for browsers. `LiveSalt`/`LiveRoster` signalling
  binds learned UDP addresses to the salt, so a NAT rebind doesn't deafen
  the room. `jam`-only hubs don't even create session directories. With
  `--live-tape` (or `JAMJAR_LIVE_TAPE=1`) it also keeps a rehearsal
  tape — see below.
* **Clients** — the TUI (`--live`, or `--live-ws` to force the carrier),
  the egui desktop app (UDP with WS fallback; fold panel with per-source
  buf/jitter and bloom reset; `--probe` verifies a jam room headless),
  and the **hub web page** — WebCrypto + wasm Opus + delay-line rings,
  no install. All share `crates/live` (pure, wasm-safe).
* **The selector (for humans, not admins)** — run the hub with
  `--mode both` and the join page is two big cards: *"Jam live — nothing
  is recorded"* and *"Record a song — perfectly aligned, saved"* —
  unless the hub runs with `--live-tape`, when the first card honestly
  says *"a tape will be kept"*. One tap
  each, plain words, nothing to configure. The choice rides `Join.live`;
  the hub still has the last word (`Welcome.mode`), so single-mode hubs
  keep working with one honest Join button. `/api/state` publishes the
  room mode; `?m=jam|record` pre-picks, and invites on `both` hubs carry
  **both** links (Telegram push and e-mail bodies offer them labeled) —
  the jam link goes straight to the fold (tap and play), the record link
  keeps the setup lobby with the pick pre-chosen. One invite, one use,
  whichever link is opened.
* **Measured, passive** — every fold source shows
  `buf / net ~rtt/2 / jit` computed from the delay line's own arrival
  numbers. A rough burst makes the line **bloom** (grow) instead of
  stuttering, with a one-click reset back to tight. There are no probe
  tones anywhere: measurement never touches the audio path.
* **What LIVE never does** — record. The grid stays the take-perfect
  system; the fold's key never exists on disk anywhere.

## Deploying it

`both` is the recommended deployment mode (`JAMJAR_MODE=both`; the compose
file sets it). **Map `9443/udp`** alongside TCP if you can — native
clients (desktop/TUI) prefer UDP and fall back to the WS carrier without
it (works, more jitter); the browser fold always rides WS, so nothing
hard-breaks either way. Remember the two-port split
([INTERNET.md](INTERNET.md)): site 9444, carrier 9443, both announced via
`JAMJAR_PUBLIC_URL` + `JAMJAR_WS_URL`. The macOS `jamjar hub` verb
defaults to `JJ_MODE=both`. Native clients *ask* for the fold (TUI
`--live` / `JAMJAR_LIVE=1`; the desktop records unless `JAMJAR_LIVE=1`) —
a jam-only room folds everyone regardless, and the desktop's fold panel
lights up there unchanged.

## Keep the rehearsal tape (`--live-tape`)

A fold jam is ephemeral by design — but rooms asked to hear yesterday's
riff. `--live-tape` adds the smallest honest thing: **each member
uploads its own capture** (the Opus frames it was already sending),
stamped with a pong-anchored hub clock, and the hub lays them onto
absolute 20 ms slots, one `tape.wav` per member. Wire contract:
[LIVE-WIRE.md](LIVE-WIRE.md#the-tape-lane-live-tape-optional-off-by-default).

* **Consent stays visible** — every join surface (cards, invites,
  dashboard) swaps to "a tape will be kept", and a red **REC** badge
  shows in the room while the lane is open.
* **Privacy is unchanged in kind** — the hub stays blind to the fold;
  it only ever receives what each member deliberately uploads, and the
  per-lane capability token (SHA-256 over the session key) means one
  member cannot write into another's tape.
* **Alignment is rehearsal-grade** — stamps come from NTP-style pong
  estimates, so expect tens of milliseconds of slop between members.
  Gaps are silence, never a left-shift. For sample-accurate multitrack,
  that is what grid mode is for — the bundle README says so too.
* **Review and export** — the dashboard lists the session with a
  *rehearsal tape* badge; `/tape/<session>` plays takes side by side;
  `/bundle/<session>` zips stems + a summed `mixdown.wav` + README.
* Sessions rotate when the room empties, so each jam is its own folder.

## Why this shape (and not WebTransport)

The original spike proposed WebTransport (HTTP/3 datagrams) as the fold
transport and named fair kill criteria. Reality picked better: **raw UDP
beside the existing port + the existing WS as carrier** gives browsers a
working path in *every* browser that can already do a jam (Firefox
included — the WebTransport gap would have split the band), needs no new
ALPN/TLS machinery beside rustls, and survives the NATs jamjar exists for:
where datagrams die, the sealed envelopes simply ride TCP with a few ms
more jitter, invisibly. QUIC would have been a second networking stack to
operate, monitor, and debug, to solve a problem the WS fallback was
already within milliseconds of.

The harder truth from the spike still stands, though: below ~25 ms you
are in **acoustic-loop territory** — monitoring must be headphones-tight
and the fold mix personally right, or the band fights the latency instead
of playing. That's why the fold is opt-in, why every source carries its
own jitter readout, and why the fallback to "it's rehearsal, grow the
buffer" is a button, not an error.

## Verified, and what's left

Verified: the hub's `fold_udp_end_to_end` integration test (UDP↔UDP,
WS→UDP, UDP→WS, replay rejected); two real headless-Chrome members
folding tone through the relay (send → relay → open → decode at ~13 ms
arrival jitter); the desktop fold headless in both directions via
`--probe` (two members over the loopback relay saw each other's rows,
jit ~9–18 ms, bloom engaging under a starved silent device, exactly as
designed).

Verified for the tape: `tools/tape_e2e.py` — two real headless-Chrome
members on a `both --live-tape` hub: consent copy, REC handshake, JTP1
upload over the browser socket, hub placement of exactly 150 tone
slots per member (holes stay exact silence), wav finalize, session
rotation, and the serve side (`/api/session`, wav download, zip bundle
with stems + mixdown). Against a RUNNING production hub (Docker included,
API-only) the same lanes are proven by `tools/tape_proof_remote.py`:
`JJ_PROOF_BASE=https://hub:9444 JJ_PROOF_WS=hub%3A9443 JJ_PROOF_TOKEN=*** python3 tools/tape_proof_remote.py`.

Remaining honest edges: the **speaker-side drain** (browser
ScriptProcessor-era pull, desktop output) needs a live audio device —
verified up to the callback headless, in-the-room on a Mac is the next
check; **WAN behaviour** of the fold (bloom dynamics over 80+ ms paths,
UDP survival behind carrier-grade NAT) is measured only on LAN so far;
and multi-hub (fold in one town, grid recording in another) is not a
thing — pick the room together.
