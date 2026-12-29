# jamjar

![jamjar](brand/logo.svg)

Internet jam sessions with per-player multitrack recording. Interval
loop jamming (NINJAM lineage): you play interval N while hearing
everyone's interval N−1 over a shared click grid. Latency stops mattering —
the bar is the buffer — and stems are aligned **by construction**.

Status: hub + standalone client + **REAPER (CLAP)** + **GarageBand/Logic
(Audio Unit)** plugins done — zero-terminal joining via invite links, session
browser with one-click bundle export, sample-rate-agnostic audio, full AU
chain verified on real macOS hardware (`auval` + live audio). Internet play:
see [docs/INTERNET.md](docs/INTERNET.md). MIT.

![hub terminal](docs/img/hub-terminal.png)

![architecture](docs/img/architecture.svg)

## Documentation

| Doc | For |
|---|---|
| **[Player's & host's guide](docs/USER-GUIDE.md)** | musicians — join a jam, run a session, get the recording. No programming knowledge needed |
| **[Technical documentation](docs/TECHNICAL.md)** | how and *why* everything works — grid, clock sync, wire protocol, sample-rate bridge, formats, verification gates — with schematics |
| **[Internet guide](docs/INTERNET.md)** | playing beyond the LAN: TLS, router setup, VPS option |
| **[LIVE-MODE design spike](docs/LIVE-MODE.md)** | the road not (yet) taken: sub-100 ms ensemble play over WebTransport — design, trade-offs, kill criteria |
| [PLAN.md](PLAN.md) | phase history and backlog |

## Session browser & bundles

Start the hub with `--http` and you get a web UI (over HTTPS when the hub
runs with `--cert/--key`): the live room with connected players, every
recorded session with length/size/player chips, an inline **mixdown
preview** you can play right there, and a **bundle .zip** button.

![jamjar host console](docs/img/hub-console-locked.png)

**Invites, kick, join links.** Enter your host key once (top right — it is
stored only in your browser) and the dashboard gains host powers: create a
**one-use invite** for a named player (works wherever the session key works,
expires on its own, revocable), **kick** anyone from the live room, revoke
invites. Each invite comes with a **join link** — the bandmate opens it and
gets copy-ready commands for REAPER (macOS) or the standalone client, with
their name filled in. Getting the link out is its own menu: **copy**, a
**WhatsApp** share button, a **Telegram** share button, a **QR code** to
scan across the room, a native **Share…** sheet on phones — or just type an
address and **email it** (hub started with a mail-provider key) — and when
the host runs the hub with a Telegram bot token and chat id, it **posts the
invite to the band chat itself** the moment you mint it:

![invite dialog: QR, WhatsApp, share](docs/img/hub-console-host.png)

Only the invite holder's name can join on that code, and only once; visitors
without the host key can browse but change nothing.

**Or play right in the browser.** A bandmate with nothing installed can open
the invite link in a phone, tablet, or laptop browser and choose the browser
client: allow the microphone, press Join, play. The hub serves https on any
non-localhost bind by default — browsers only hand out the mic on an
encrypted page, so this works out of the box.

<table><tr>
<td><img src="docs/img/jam-web-idle.png" width="420" alt="browser jam page before joining"></td>
<td><img src="docs/img/jam-web-live.png" width="420" alt="browser jam in session"></td>
</tr></table>

The browser page is a full mixer at your ears: a card per bandmate with
**volume, pan and mute**, a **reverb send** (listener-side only — others
still hear you dry), a **noise gate** that keeps room bleed off the stem,
and a small **network footer**: your round-trip time plus each bandmate's,
with a dropout tally when someone's pipe goes bad. Your mix is remembered
by the hub **under your name**, so it follows you from laptop to phone.
If your connection stumbles, the page says *catching up* instead of
pretending; the grid never waits for a late interval.

**A shared backing track.** The live-room card in the host console takes a
WAV upload and streams it onto the grid as the virtual band member
*backing*: everyone hears the same take at the same bars, it can be mixed
and muted like any player (the name `backing` is reserved for it), and it
lands in the bundle as a stem — no DAW clicking along to a phone speaker.

![host console: live room with players and the backing transport](docs/img/hub-console-live.png)

**The tape — hear the jam the morning after.** Every session card links to
`/tape/<session>`: a review page that plays the real stems back on the
original grid. A timeline shows who was in the room take by take (read
straight from the stems on disk), you can mute, solo or **spotlight** any
track while listening, and pin **take-anchored notes** — *take 12, keep
this one* — that travel inside the bundle as `notes.json`. A jam poster,
generated from the session's own presence data, comes out of it too. No
DAW, no download required to relive it.

![the tape mid-playback: presence timeline, spotlight on ana, take-anchored notes](docs/img/tape-page.png)

**Zero-terminal joining (macOS).** Bandmates install the free join handler
once — `curl -fsSL
https://raw.githubusercontent.com/spidertje/jamjar/main/tools/macos/install-join.sh | sh`
— and from then on clicking an invite link's **Open in REAPER** button writes
their session config to `~/.jamjar/config.env` and launches REAPER. The jamjar
FX reads that file (explicit env vars still win), so there is nothing to type,
ever, on either side. Hosts get the same simplicity: `tools/macos/jamjar host`
installs the handler, starts the hub + dashboard, and opens your browser.

A bundle is the post-jam product, built on demand by `jamjar-pkg`
(also available standalone): grid-aligned **stems per player** (missed
intervals stay silence — stems can never drift against each other), a
reference **click** track, a 16-bit **mixdown** you can text to anyone,
and a minimal **`jamjar.rpp`** — open it in REAPER and the whole jam is
there, tempo set, every track aligned at zero. One zip, no manual work.

```sh
jamjar-hub --addr 127.0.0.1:9443 --dir ./sessions/live --http 127.0.0.1:9444
# browse http://127.0.0.1:9444 — or package by hand:
jamjar-pkg ./sessions/live --out ./bundles

# optional: invites (and a session-open hello) auto-post to your band's
# Telegram chat — create a bot with @BotFather, add it to the group:
jamjar-hub --addr 127.0.0.1:9443 --dir ./sessions/live --http 127.0.0.1:9444 \
           --tg-token <bot-token> --tg-chat <chat-id> --public-url <your-reachable-url>

# or in a container (image builds on CI, details in docs/INTERNET.md):
# JAMJAR_MODE=both turns the join page into the two-card picker
# (jam live / record a song) and invites carry both links;
# map 9443/udp too, or native fold clients ride the websocket carrier.
# The SITE is 9444, the AUDIO carrier is 9443 — tell invites both:
docker run -p 9443:9443 -p 9443:9443/udp -p 9444:9444 \
           -e JAMJAR_TOKEN=<session-…-key> -e JAMJAR_MODE=both \
           -e JAMJAR_PUBLIC_URL=https://THIS-HOST:9444 \
           -e JAMJAR_WS_URL=wss://THIS-HOST:9443 \
           ghcr.io/spidertje/jamjar-hub:latest
```

## REAPER on macOS (the easy lane)

One command walks you through everything:

```sh
git clone https://github.com/spidertje/jamjar.git
cd jamjar
tools/macos/jamjar install   # builds (incl. libopus, no Homebrew) and
                             # registers ~/Library/CLAP/jamjar.clap
```

Session settings (URL, key, your name, hub folder, bpm) live in
`jamjar.env` — one file, sane defaults, edit or leave.

```sh
tools/macos/jamjar hub       # terminal A: the hub (Ctrl-C stops)
tools/macos/jamjar gate      # headless proof the whole stack works
tools/macos/jamjar reaper    # launches REAPER wired to the session

The jamjar FX bridges any project sample rate (44.1 kHz GarageBand/Logic,
96 kHz sessions…) to the hub's 48 kHz grid automatically — resampling
happens inside the plugin, the grid stays exact.
```

Then in REAPER:

1. Insert a track, click the **FX** button, type `jamjar`, **Add**.
   (No jamjar entry in the list? Run `tools/macos/jamjar doctor`.)
2. Set project tempo to the session bpm (default 120).
3. Press play. The click starts on bar lines; everyone else's audio
   arrives one interval behind the grid — that delay is by design.

**Is the plugin actually loaded and connected?** The plugin writes a
heartbeat the moment REAPER loads it:

```sh
tools/macos/jamjar status
# [OK] plugin LOADED and CONNECTED as 'daw' -> ws://127.0.0.1:9443
#      sent 42 intervals, heard 39, dropouts 0 (last heartbeat 2s ago)
```

`status` distinguishes "REAPER never loaded it" from "loaded, but the
hub isn't running" from "playing fine, then REAPER quit". `doctor`
checks every other step (toolchain, libopus, CLAP registration, hub
port) with a fix hint per line.

### The pre-P3 listening gate

Before judging the whole project, verify these five things in REAPER —
all must hold:

- [ ] `jamjar gate` ends with `GATE PASS` (proves hub, sync, codec,
      plugin and recording work headlessly, no DAW involved)
- [ ] `jamjar status` shows `CONNECTED` with `sent`/`heard` climbing
- [ ] click only starts when the transport is playing, and starts on a
      bar line
- [ ] your own input is **not** echoed back to you (you hear everyone
      but yourself, live)
- [ ] after ~1 minute, the hub's session dir has `interval_*.wav` per
      player (default `~/jj-hub/`), exact-length and grid-aligned

## GarageBand / Logic (Audio Unit)

GarageBand and Logic only load Audio Units, so jamjar ships an AUv2
component too. It runs the exact same session core as the CLAP plugin
(same hub, same grid, same sample-rate bridge), installed per user with
one script:

```sh
cargo build --release -p jamjar-au            # or download the CI artifact
tools/macos/bundle-au.sh                      # -> dist/JamJar.component
tools/macos/install-au.sh                     # installs + auval verification
```

In GarageBand: create an **Audio Track**, open the plugin list (Audio
Units > Effects) and add **jamjar**. Join by clicking your invite link
first — the plugin reads `~/.jamjar/config.env` at start, so start the
host *after* joining (same zero-terminal flow as REAPER).

Honest v1 limitation: AU jamjar follows the **hub** clock, not GarageBand's
transport. Play along to jamjar's own click and keep the project tempo at
the session bpm (default 120); the click you hear is the authority for the
recording grid either way, so stems from GarageBand still line up with
everyone else's.

The macOS CI job (cross-build universal `JamJar.component` → `plutil` →
codesign → `auval`) is ready in `.github/workflows` — note GitHub only runs
macOS jobs on paid plans or self-hosted runners. The exact chain was
verified on real Mac hardware: Apple's `auval` reports **AU VALIDATION
SUCCEEDED** (macOS 15.7), and a live gate against a real hub proved audio
through the installed component.

## Standalone client (Linux/Windows/macOS, no DAW)

```sh
cargo build --release
```

**Linux (dev container):** `source tools/env.sh` first (local
libopus/alsa in `~/.local`; build with `bash tools/build_local_deps.sh`).
Windows: `vcpkg install opus` then set `PKG_CONFIG_DIR` per vcpkg output,
or use WSL/Linux for the first test.

**1. Hub** (any box, needs an open port):

```sh
./target/release/jamjar-hub --addr 0.0.0.0:9443 --dir session1 \
    --bpm 120 --bpi 8 --token "your-session-key"
    # (or set JAMJAR_TOKEN in the environment instead of --token;
    #  without either, the built-in demo key is used and the hub says so)
    # optional: --bitrate 64 (kbps, 16–256) — announced to every client,
    # so the whole band encodes at the rate your uplink can carry
```

**2. Each player:** set the session key in the environment
(`JJ_TOKEN` or `JAMJAR_TOKEN`), then:

```sh
./target/release/jamjar-client --name alice --url ws://HUB-IP:9443
# pick the mic interactively, or: --in 2   /  --in "Focusrite"
# same for output:                      --out 1 / --out "HD681"
```

**Which mic?** `jamjar-client --devices` prints every input/output with a
number (`*` marks the system default). Run with no `--in`/`--out` in a
terminal and the client shows a numbered picker — Enter keeps the default.
`--in`/`--out` accept the number or a name substring; scripted runs (piped
stdin) never get a prompt.

A real session on macOS — device picker (webcam mic chosen by name
substring), a bandmate joining mid-jam, and per-interval stats on exit:

![standalone client on macOS](docs/img/client-terminal.png)

You hear click + everyone else's previous interval. Stems land in
`session1/<player>/interval_<N>.wav` exactly grid-aligned; merge per
player or hand to a DAW — `session.json` carries bpm/bpi/t0.

**Requirements per player:** wired internet, 48 kHz-capable device,
closed-back headphones, **never Bluetooth**.

## GUI client (egui — Linux/Windows/macOS)

Same session, same grid, same stems — with a window instead of a
terminal. `crates/desktop` is its own mini-workspace (it can't share the
root workspace's wasm pin):

```sh
cd crates/desktop && cargo build --release
./target/release/jamjar-desktop          # fill url/token/name, press Join
```

![jamjar desktop, live two-person session on macOS](docs/img/desktop-gui-mac.png)

The room strip is live telemetry, not decoration: RTT pill plus
heard/sent/drops per player (green pill ≤ 150 ms, amber ≤ 400 ms, red
"!" once dropouts pile up). The big counter is the hub's take number —
it is the same grid the hub records stems on. The mic meter shows the
captured peak in dBFS; TRANSMITTING/MUTED toggles the input.

Headless/ci-friendly env vars (all optional):

| var | effect |
|---|---|
| `JAMJAR_URL` / `JAMJAR_NAME` / `JAMJAR_TOKEN` | prefill the join form |
| `JAMJAR_AUTOJOIN=1` | join immediately on launch (zero-click bandmate flow) |
| `JAMJAR_SHOT=/path.png` | grab a frame after `JAMJAR_SHOT_AFTER` seconds (default 12) and write a PNG — the screenshot above was made exactly this way |

macOS: `tools/macos/bundle-app.sh [dir]` wraps the binary in a minimal
`.app` (with `NSAppSleepDisabled` — App Nap starves the network loop and
the whole session goes deaf, so ship the bundle, not the bare binary).

## macOS dev setup (what `install` runs under the hood)

No Homebrew required:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
bash tools/macos_setup.sh        # builds libopus into ~/.local, sets env
```

then `source tools/env-macos.sh` before cargo commands.

## Layout

- `crates/engine` — grid clock, Opus codec, binary frame protocol,
  stems, click, sample-rate bridge (pure, unit-tested)
- `crates/hub` — WebSocket relay + recorder + dashboard/invites
- `crates/client` — standalone app (cpal)
- `crates/plugin` — CLAP plugin (REAPER); the shared session core;
  writes `~/.jamjar/status.json`
- `crates/au` — AUv2 component (GarageBand/Logic) over the same core
- `crates/sim` — headless 3-player integration demo
- `tools/macos/jamjar` — install / hub / gate / reaper / status / doctor
- `tools/macos/bundle-au.sh`, `install-au.sh` — AU packaging & install
- `tools/verify_session.py` — session bundle checker (frames + content)
- `docs/` — user guide, technical doc, internet guide, screenshots,
  schematics
- `PLAN.md` — full phase plan

## Plugin status file

The CLAP plugin keeps `~/.jamjar/status.json` (override:
`JAMJAR_STATE_FILE`) updated from its network thread:

- `connected` — joined the hub; refreshed every 5 s with
  `sent/heard/dropouts` counters (a fresh `ts` proves REAPER is
  running it right now)
- `disconnected` — with the reason (e.g. hub refused), retrying in
  the background
- `stopped` — the plugin instance went away (REAPER quit / FX removed)

## Security notes

- The session key is compared in constant time; supply it via `--token`
  or `JAMJAR_TOKEN`. Without one, the hub starts with the built-in demo
  key and prints a warning — never run that beyond a trusted LAN.
- Wire traffic is Opus audio + JSON control over WebSocket. The hub speaks
  `wss://`/HTTPS natively (rustls) with `--cert/--key`; plain `ws://` is
  fine on a trusted LAN, anything crossing untrusted networks should use
  the TLS mode (see [docs/INTERNET.md](docs/INTERNET.md)).
- Player names are validated server-side (1–32 chars, `A-Za-z0-9_-`) —
  they map to stem directories, so separators and traversal are rejected;
  duplicate names are rejected too. Max 16 players per hub.
- Binary frames are schema-checked (magic, version, kind, bounds, payload
  size cap); clients validate the grid announced by the hub.
