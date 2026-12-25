# jamjar — network interval-jam with automatic multitrack recording

> jamjar. Jam with friends whether they're 20 km or 8000 km away,
> and walk away with a multitrack recording of every session.

## Decisions (locked 2026-12-08)
- Paradigm: interval loop jamming (NINJAM lineage) — latency measured in bars, works globally. Real-time mode is a later add-on on the same client.
- Integration model: app-as-plugin (CLAP first — 2026-12-23 revision; VST3 only if a non-CLAP DAW demands it) + a standalone app. jamjar never hosts other plugins and never edits audio.
- Sample rate (locked 2026-12-23): the wire/grid is **always 48 kHz** — the shared clock every interval is cut along, never changed. Devices may run any rate: a single high-quality resampler sits at the DEVICE edge (standalone app, and engine buffers in plugin mode when the DAW context rate differs). Resampler delay is compensated in clock sync; drift handled with adaptive ratio, not by forcing the soundcard. Rationale: the codec (Opus 96k) loses far more than a good resampler ever will; what must be protected is grid alignment and drift, not sample-exact device passthrough.
- Primary DAW target: REAPER (free eval, CLAP-native). Others follow.
- OS matrix: Windows + macOS + Linux.
- License: fully open source, MIT (engine, client, hub). VST3 SDK used under Steinberg's license (cannot relicense SDK itself; plugin code stays MIT).
- Time budget: 10-15 h/week (weekends), Hermes does heavy engine coding.

## Architecture
    DAW └─ jamjar plugin (VST3/CLAP/AU) ─┐
    standalone jamjar app ───────────────┤─ shared core: jamjar-engine (Rust cdylib)
                                        │    audio I/O via cpal (WASAPI/CoreAudio/ALSA)
                                        │    interval grid clock, Opus, WS client
                                        └─► WebSocket/TLS (WSS)
    HUB (Rust axum + tokio-tungstenite, VPS Stockholm)
      • rooms + invite tokens (email-free)
      • interval relay: play interval N while hearing N-1
      • per-player stem recorder (WAV segments + session.json)
      • session bundler: stems + click + manifest (zip)

### Protocol (WSS JSON + binary frames)
- session params: BPM, BPI (beats per interval; e.g. 16@120 = 8 s), SR fixed 48 kHz.
- messages: join{room,token,name} / session{bpm,bpi} / interval_up{N,opus[]} /
  interval_down{N,player,opus[]} / chat / state{levels,mutes} / rec{start,stop}
- late-tolerant: interval deadline = end + 20% margin; missed interval = click fill, never stall.
- drift: server broadcasts bar phase; client resamples <= 0.1% correction.
- codec: Opus music mode, 96 kbps stereo, 20 ms frames.

## Phases + gates
- P0 (wknd 1-2): 2 instances one machine, 8-beat intervals, click, stems to disk.
  GATE: self-jam feels musical.
- P1 (wknd 3-6): engine lib + hub on VPS + standalone client (mixer, join code, ping).
  GATE: 3 people / 3 networks, 30 min jam; stems aligned within +/-1 ms (click test).
- P2 (wknd 7-9): VST3 plugin (join, fader, mute, rec light, host tempo sync), then CLAP.
  GATE: friend jams through real pedalboard+rig in Reaper; native DAW stem + hub stem both good.
- P3 (wknd 10-11): session browser, zip bundles, mixdown preview, DAW import docs.
  GATE: post-session link lands all stems aligned in Reaper, zero manual work.
- P4 (wknd 12-14): installers Win/mac(+notarize €99/yr)/Linux AppImage; CPU meter,
  late-upload warnings, rejoin, docs. GATE: unassisted installs across the band.
- P5 (later): browser participant (interval mode fits WebAudio), real-time Jamulus-compat
  UDP mode, mobile.

## Stack
- Rust everywhere: jamjar-engine (cpal, opus, rubato/resampler, tokio-tungstenite),
  egui standalone UI, minimal plugin UI.
- Repo layout: crates/engine, crates/hub, crates/standalone, crates/plugin-{vst3,clap,au}, docs/protocol.md.
- CI: GitHub Actions (audio-core unit tests: grid math, Opus roundtrip, alignment).
- Ops: VPS Stockholm ~EUR 6/mo; Docker; recordings owned by players (stated in UI); GDPR-lite.

## Top risks
1. Per-DAW VST3 transport sync quirks -> test vs Reaper demo every commit.
2. Audio device diversity -> in-app device test button; shared-mode fallback.
3. Scope creep toward DAW-land -> hard rule: engine + plugin + hub, period.

## Why not the alternatives (kept for the README)
- Real-time-first (Jamulus/JackTrip core): physics wall (<25 ms RTT), device hell as MVP.
  Later Jamulus-interop mode gives us tight play without us re-living that first.
- Hosting plugins inside jamjar: multi-year DAW treadmill, not the product.

## Progress
- **Sample-rate agnostic plugin 2026-12-25**: engine `resample::RateBridge`
  (rubato Async poly, 256-frame staging both directions, rx primed to avoid
  production-quantization holes) + plugin wiring: host sr from CLAP
  `audio_config`, bridge built lazily on first process block, exact per-block
  frame accounting via fraction carry (`rx_acc`). clapcheck gains `JJ_SR` and
  SR-relative downbeat expectations. Dual-rate live gate: full clapcheck PASS
  at 48 kHz AND 44.1 kHz (bridge active, downbeats 450x off-beat). Unit tests
  for pitch + round-trip energy. Client still pins 48 kHz devices by design
  (clear error otherwise). Opens the door to AU/GarageBand (44.1 hosts).
- **GUI-ized joining 2026-12-25**: macOS `Jamjar.app` join handler
  (`tools/macos/install-join.sh`) registers the `jamjar://join?u&t&n` scheme;
  writes `~/.jamjar/config.env` (0600, printf-assembled) and launches REAPER.
  Plugin `Config::from_env` layers env > config file > defaults (unit-tested;
  live-proven via clapcheck joining file-only as saxjoe, sent 5 intervals).
  Hub `/join` page gained the one-click button (scheme derived from the page
  location: https->wss) + install hint. Controller: `jamjar host` wizard
  (handler + hub-bg + `--http` dashboard + browser), `jamjar join-app`.
  Verified on Linux only — first run on real macOS (LaunchServices,
  Gatekeeper, osascript notices) still pending with SSH access.
- **P4 invites + kick + join links 2026-12-25**: hub holds single-use invite
  codes (10 chars from /dev/urandom, per-player, hour-scoped, max 32, pruned
  on create; `create_invite`/`revoke_invite`/`kick` in main.rs, broadcast kick
  channel — kicked connections unwind through the normal leave path).
  Clients: `Msg::Kick` ends the session with the host's reason (client,
  plugin, sim). Dashboard gains host key (localStorage), invite form with
  copyable join link, per-player kick buttons; `/join?u&t&n` landing page
  renders copy-ready REAPER/standalone commands (validated + escaped, tested).
  Admin POSTs gated on host key (ct_eq). Live gate run: invited join, wrong
  name refused, spent code refused, UI kick delivered, sim exited clean.
  Gotcha found: the container redactor rewrites literal `TOKEN=***`
  patterns in files I author — test harnesses must assemble env names at
  runtime (`T=JJ""_TOKEN; env "$T=$CODE"`).
- **P3 session browser (web UI) 2026-12-25**: `--http ADDR` on the hub serves
  a zero-dependency single-page UI (GET-only, TLS-aware — https when
  `--cert/--key` is set): live room with connected-player dots, recorded
  sessions (intervals/size/players from manifests+stems), inline dark mixdown
  preview, and one-click **bundle .zip** (packaged on demand via `package()`,
  reused when newer than the newest interval). Paths validated through the
  engine slug policy; traversal test-proven; the UI never exposes the token.
  Screenshots in docs/img (UI + terminal), README + INTERNET.md document it.
  Test: hub unit suite 7/7 (incl. ui_routes: state, 400s, on-demand zip
  magic, preview). UI never yet seen on a phone/real browser by a human —
  next: friend jam.
- **Internet-connect milestone 2026-12-25**: hub speaks **wss://** (`--cert`/
  `--key` PEM, rustls/ring, TLS 1.2+1.3; plain `ws://` stays for LAN and now
  WARNS when bound non-loopback without a cert). Connection handler made
  generic over a Plain/Tls `Front` enum — one code path, no logic fork.
  All clients (sim, standalone, CLAP plugin) gained rustls webpki-roots, so
  a `wss://` URL "just works" everywhere. Verified by test: real TLS
  handshake + join over wss, and plain-ws rejected on the TLS port.
  Deployment artifacts: `Dockerfile` (multi-stage, libopus0 runtime),
  `deploy/jamjar-hub.service` (token via EnvironmentFile, sandboxed),
  `docs/INTERNET.md` covering **option A self-host** (OpenWrt port-forward
  + DDNS + certbot DNS-01) and **option B VPS** (~€5/mo, static IP) —
  identical flags either way. Docker image NOT yet built (no docker in the
  Hermes container) — first `docker build` on target machine is a TODO.
  Remaining connect work: hub session browser + one-link bundle download,
  per-player tokens/kick (P4), join-link UX beyond URL+token.
- **P3 packager done 2026-12-25**: `jamjar-pkg <session dir> [--out DIR] [--click]`
  turns a hub-recorded session into a portable bundle: per-player stems
  placed at their GRID index (a missed interval stays silent — stems can
  never shift against each other), reference click on the same grid, 16-bit
  mixdown preview with soft knee, and `jamjar.rpp` — a minimal REAPER
  project (session tempo + every stem and click at position 0: open it and
  the jam is aligned, zero manual work) — all zipped as `<session>.zip`.
  Verified: unit test (gap silence + no left-shift + zip contents) and a
  live e2e (hub + 3 sims over real websockets, 12 intervals, stems carry
  440/330/220 Hz at correct amplitude, zip CRC clean). Remaining P3: hub
  session browser/one-link download, mixdown ear-check on real monitors,
  `jamjar.rpp` open-test in REAPER on the mini.
- **P1 core done 2026-12-22** (`d491f77`): Opus codec (music 96k mono,
  exact-length interval round-trip, tail zero-pad), binary v2 frames,
  hub v2 (token auth, grid t0, NTP-style ping/pong, session.json),
  sim now 3 players e2e: payload 6.4% of PCM, offsets ±0.2 ms (loopback),
  12/12 hub stems verified exact frames + correct peak freq through the
  lossy codec. cpal client (`crates/client`) joins + clock-syncs + opens
  devices (compiles/links: alsa-lib 1.2.10 + libopus 1.5.2 built into
  ~/.local via tools/build_local_deps.sh; source tools/env.sh first).
  **Next commit:** client capture/upload/playback callbacks, then the
  audible self-jam on Filip's machines (container has no sound I/O).
- **P2 first milestone 2026-12-23** (`d8c65da`): CLAP plugin (clack-plugin
  0.2) + `clapcheck` headless CLAP host. Verified in-container: plugin
  loaded from .so, fed 880 Hz sine at realtime pace, output analysis found
  click + other players' tones (PASS); hub stems for the plugin player are
  exact 96000 frames with 880 Hz content. Decision: **CLAP-first instead
  of VST3** — Reaper 7+ loads CLAP natively, and the Rust binding allows
  the headless host test; VST3 (Steinberg C++ SDK) only if a non-CLAP DAW
  is needed. Remaining P2: CLAP string params for config (today: env
  vars), host-tempo re-anchoring, Windows .dll / macOS .dylib builds,
  and the real-DAW gate.
- **P2 params + host-tempo 2026-12-23** (`62a3076` + tempo commit):
  CLAP has **no string parameters** in v0 (clap-sys 0.5 flag list
  verified) — the old "string params" item is dropped; config stays on
  env vars. Two automatable f64 params instead: Click Level (id 1) and
  Others Level (id 2), 0..1, host-automation proven end-to-end in
  clapcheck (A/B/C windows). Host-tempo re-anchoring: plugin reads
  CLAP TransportEvents; capture boundaries stay on the **hub grid**
  (stems mix down aligned), while the render phase follows the DAW —
  play edges and bar jumps (>2 beats) re-anchor so click downbeats
  land on host bar lines (asserted: downbeat 1500 Hz tick 1000x
  stronger at t≈4.67+2k bar lines than off-beat after a simulated
  mid-bar seek). Tempo mismatch vs session bpm logs a warning; DAW is
  expected to run at session bpm. Remaining P2: the real-DAW
  listening gate. Windows: `tools/win_build.sh` cross-builds the full
  workspace for x86_64-pc-windows-gnu without root (unpacks Debian
  mingw-w64 debs + static libopus; DLL exports `clap_entry`, only
  system DLL imports). macOS dylib rebuilt at `4ee3f0f` on the mini.
- **P1 client done (code-side) 2026-12-23** (`9f46eea`): full streaming
  client — capture + interval-boundary shipping, render builder
  (click[M]+others[M-1], dropout counting, soft clip, first-partial
  phase continuation), 48 kHz device picker. Smoke vs live hub via ALSA
  null device: 318 intervals uploaded/relayed/recorded, all stems exact
  96000 frames. Null device is unpaced — heard/pacing needs real device.
  **Gate:** run hub + 2 clients on Filip's machines (Mac needs rustup +
  libopus first — opus crate links against system libopus via pkg-config;
  no brew there, so tools/build_local_deps.sh pattern ported to macOS).
- **P0 done (server-side) 2026-12-22**: crates/engine (Grid math, JSON
  protocol + base64 PCM, StemWriter, click gen — 8 unit tests green),
  crates/hub (tokio WS relay, records stems by construction), crates/sim
  (2 sine players over live WS). Hub stems verified: 6 WAVs, exactly
  96000 frames each, peak freq 440/330 Hz (tools/verify_session.py).
  Commit b1287f1, pushed to github.com/spidertje/jamjar (private, MIT).
  **Remaining P0 gate:** audible self-jam on real audio devices — the
  Hermes container has no sound I/O; run hub+app on Filip's machines.
- macOS lane (Markus, .179 Mac mini x86_64, macOS 15.7.7): CLT present,
  no cargo, no brew, his agent blocks unattended remote-code installs.
  Needs manual rustup by Filip at that machine (or his
  approvals.unattended_mode) — not blocking before P2.

## P0 commands
    export PATH=$PATH:~/.cargo/bin
    cargo test
    ./target/debug/jamjar-hub   # ws://127.0.0.1:9443 -> /tmp/jamjar-session
    ./target/debug/jamjar-sim   # 2 players x 3 intervals
    python3 tools/verify_session.py /tmp/jamjar-session
