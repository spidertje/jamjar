# jamjar

![jamjar](brand/logo.svg)

Jam with your band over the internet — **and the jam is already recorded**:
one audio track per player, aligned on the grid by construction, ready to
mix the morning after. MIT licensed, self-hosted, no account, no cloud.

jamjar exists because distance shouldn't cost you either the *playing* or
the *tape*. You run one small hub; everyone else just clicks a link.

## Two ways to play

| | 🎙 **Record a song** | 🎸 **Jam live** |
|---|---|---|
| what you hear | click + everyone's **previous bar** | everyone at roughly **tens of ms**, like a foldback monitor |
| internet latency | irrelevant up to a bar (~1.9 s round trip) | comfortable on a good connection, degrades gracefully |
| recording | **yes** — a stem per player, grid-perfect, exported as a bundle | **never** — nothing is written to disk, by design |
| for | songs you want to keep, takes, async bandmates | rehearsals, writing riffs together, noise |

The hub runs one of three modes — `grid`, `jam`, or **`both`** (recommended
for deployments). On a `both` hub the player's page is two big cards with
those exact words: the band agrees on one, everyone taps it, done. Nothing
to configure, no jargon anywhere in the player's path.

![the two-card picker: jam live, or record a song](docs/img/jam-pick.png)

Record mode is the NINJAM lineage: you play interval *N* while hearing
everyone's interval *N−1* over a shared click. One bar of "buffer" swallows
the network — a Riga↔Amsterdam jam locks in exactly like a room jam — and
the stems line up perfectly *because they are slot-based, not
timestamp-based*. A missed interval becomes exact silence, so nothing ever
drifts against anything.

Jam live mode is the fold: every player's audio is sealed end-to-end,
relayed blindly by the hub, and played back through a small adaptive delay
line. The hub never opens the audio and never stores it.

## Quickstart — the hub

**Docker** (a box on your LAN, or any small VPS):

```sh
docker run -d --name jamjar-hub --restart unless-stopped \
  -p 9443:9443 -p 9443:9443/udp -p 9444:9444 -v jamjar-data:/data \
  -e JAMJAR_MODE=both \
  -e JAMJAR_PUBLIC_URL=https://THIS-HOST:9444 \
  -e JAMJAR_WS_URL=wss://THIS-HOST:9443 \
  -e JAMJAR_TOKEN=your-s…here \
  ghcr.io/spidertje/jamjar-hub:latest
```

Pick one long word (or generated string) as the session key — everyone in
the band needs it, and it's the only credential anywhere. Open
`https://THIS-HOST:9444`, accept the self-generated certificate once (its
fingerprint is in the log), and you're hosting. **The site is 9444, the
audio carrier is 9443** — both URL env vars above matter on a LAN, or
invite links send players to the wrong socket. Router forwarding, Let's
Encrypt, the compose file, reverse-proxy notes:
[docs/INTERNET.md](docs/INTERNET.md).

**macOS host** (and no terminal afterwards, for you or the band):

```sh
git clone https://github.com/spidertje/jamjar.git && cd jamjar
tools/macos/jamjar install   # one-time build (incl. libopus, no Homebrew)
tools/macos/jamjar host      # hub + dashboard in the background, opens browser
```

**Trusted LAN, just looking** — plain http, no TLS ceremony:

```sh
cargo build --release
./target/release/jamjar-hub --addr 127.0.0.1:9443 --dir ./sessions --http 127.0.0.1:9444
```

Any **non-loopback** bind automatically upgrades to https/wss: the hub
mints a private CA + certificate into its data dir on first boot. Browsers
need an encrypted page to hand out the microphone anyway, so the default
is the right thing — a real Let's Encrypt cert (`--cert/--key`) is the
zero-warning upgrade.

## What your bandmates do

**Nothing that looks like setup.** They receive an invite link (one-use,
locked to their name, expiring, revocable) and it opens whatever they're
on:

- **Phone / tablet / laptop browser** → the two-card page: allow the mic,
  tap, play. A full mixer rides along — volume, pan and mute per bandmate,
  a listener-side reverb send, a noise gate, and a network footer with
  everyone's round-trip time and dropouts. Their mix is stored on the hub
  *under their name*, so it follows them between devices. In 🎸 mode the
  same page folds live audio instead, with per-source buffer/jitter
  readouts.
- **REAPER / GarageBand / Logic (macOS)** → the invite page's **Open in
  REAPER** button — after a one-time free join handler (`curl | sh`, the
  page shows the exact line) — writes their session config and launches
  the DAW. Zero typing, ever, on either side. The jamjar FX rides the
  exact same grid at any project sample rate.
- **Desktop app** (Linux/Windows/macOS) → fill url/token/name, press Join;
  per-player telemetry pills (RTT, heard/sent/dropouts) and a fold panel
  in 🎸 mode.
- **Terminal** (any OS) → `jamjar-client --name alice --url wss://…`, with
  a numbered mic picker on first run.

![browser jam mid-session: mixer rows, reverb send, network footer](docs/img/jam-web-live.png)

![the LIVE fold in a browser: per-source buffer and jitter](docs/img/jam-web-fold.png)

How each lane is installed and driven, step by step:
**[docs/USER-GUIDE.md](docs/USER-GUIDE.md)**.

## What the host gets

The dashboard is guest-view by default — anyone can browse sessions;
nothing changes without the **host key**, stored only in your browser:

![the dashboard as a guest — sessions and tape, nothing editable](docs/img/hub-console-locked.png)

- **Invites** — one click per bandmate; on a `both` hub the invite carries
  *both* play-mode links, labeled in plain words. Share via copy,
  WhatsApp, QR code, native share sheet, email (hub started with a
  mail-provider key) — or let the hub post invites straight into the
  band's **Telegram chat** (`--tg-token`/`--tg-chat`).
- **Live room** — who is connected right now; **kick** anyone instantly
  (their recorded stem stays intact up to that point); and a **shared
  backing track**: upload a WAV and it joins as the virtual band member
  `backing`, heard by everyone at the same bars and landing in the bundle
  as a stem — no more clicking along to a phone speaker.
- **The rehearsal tape** — a hub with `--live-tape` also records live
  fold jams: each member's own take, laid on the hub clock, playable
  side by side and bundleable — consent and a REC badge everywhere.
- **The tape** — every session opens at `/tape/<session>`: the real stems
  play back on the original grid in your browser, a timeline shows who was
  in the room take by take, you can solo/mute/**spotlight** while
  listening, and pin **take-anchored notes** ("take 12, keep this one")
  that travel inside the bundle as `notes.json`. No DAW to relive it.
- **The bundle** — one zip per session, built on demand by a button or by
  `jamjar-pkg`: grid-aligned stems per player, a click reference track, a
  16-bit mixdown you can text anyone, and a minimal `jamjar.rpp` that
  opens in REAPER with the tempo set and every track at position zero.

![invite dialog: both mode links, QR, share buttons](docs/img/hub-console-host.png)

![the live room mid-jam: players, loop count, backing lane](docs/img/hub-console-live.png)

![the tape mid-playback: presence timeline, spotlight, take notes](docs/img/tape-page.png)

The hub terminal keeps a live log of joins, intervals and dropouts:

![hub terminal](docs/img/hub-terminal.png)

## Documentation

| Doc | For |
|---|---|
| **[Player's & host's guide](docs/USER-GUIDE.md)** | musicians — pick a mode, join a jam, drive every DAW lane, run a session, get the recording |
| **[Technical documentation](docs/TECHNICAL.md)** | how and *why* everything works — grid, clock sync, wire protocol, the LIVE fold, sample-rate bridge, formats, verification gates — with schematics |
| **[Internet guide](docs/INTERNET.md)** | playing beyond the LAN: the two ports, TLS, router setup, VPS option |
| **[LIVE mode](docs/LIVE-MODE.md)** | the low-latency fold: what it is, how it's built, why this shape |
| **[LIVE wire contract](docs/LIVE-WIRE.md)** | the exact jam-transport format — envelope, keys, replay rules — that every client implements |
| [PLAN.md](PLAN.md) | phase history and backlog |

## Clients at a glance

| client | platform | record | live |
|---|---|---|---|
| browser (`/jam` page, no install) | anything with a mic + https | ✔ | ✔ (fold over the ws carrier — Firefox included) |
| REAPER plugin (CLAP) | macOS (Windows/Linux buildable) | ✔ | — |
| GarageBand / Logic plugin (AUv2) | macOS | ✔ | — |
| `jamjar-desktop` (egui GUI) | Linux/Windows/macOS | ✔ | ✔ (`JAMJAR_LIVE=1`) |
| `jamjar-client` (terminal) | Linux/Windows/macOS | ✔ | ✔ (`--live`) |

![the desktop GUI mid-jam — room list, peer mixer, meters, device bar](docs/img/desktop-gui-mac.png)

![the terminal client mid-jam](docs/img/client-terminal.png)

## Security, honestly

- The session key is compared in constant time; pass it via `--token` or
  `JAMJAR_TOKEN`. Without one the hub runs on a built-in **demo key** and
  says so loudly — trusted-LAN demo territory, nothing else.
- Any non-loopback bind gets **TLS by default** (rustls; a private CA and
  leaf certificate are generated into the data dir at first boot,
  fingerprint printed at startup). Real certificates via `--cert/--key`
  remain the zero-warning option — see [docs/INTERNET.md](docs/INTERNET.md).
- Invite links are one-use, name-locked, expiring and revocable; the
  session key never appears on any public page.
- Player names are validated server-side (1–32 chars, `A-Za-z0-9_-` —
  they name stem directories), duplicates rejected, 16 players per room.
- Grid frames are schema-checked (magic, version, kind, bounds, size
  cap); failed auth is rate-limited per IP.
- LIVE audio is end-to-end encrypted with a per-session key; the hub
  relays sealed envelopes and never decrypts them.

## Building & testing

```sh
cargo build --release            # hub, client, sim, gates
cargo test --workspace           # unit + protocol tests
cargo run -p jamjar-sim          # headless three-player demo against a hub
```

In the dev container, `source tools/env.sh` first (local libopus/alsa);
`crates/desktop` is its own mini-workspace — `cd` there to build the GUI.

CI on every push: fmt + clippy `-D warnings` + all test suites (ubuntu),
a Windows lane, the Docker image, and a macOS lane that builds the AU
component and **loads and renders audio through the installed component**
on a real runner. The nastiest bugs this project ever had were timing
bugs that compile happily — so the release gates run the real binaries
against a real hub, paced in wall-clock, and *listen* to the result with
Goertzel filters (`jamjar-clapcheck`, `aucheck`, `jamjar-sim`, `auval`).

## Layout

- `crates/engine` — grid clock, Opus codec, grid frame protocol, stems,
  click, sample-rate bridge (pure, unit-tested)
- `crates/live` — LIVE wire core: sealed envelopes, delay lines, replay
  windows (pure, wasm-safe)
- `crates/play` — standalone audio core + device plumbing, shared by the
  TUI client and the desktop GUI
- `crates/hub` — WebSocket room + LIVE relay + recorder + dashboard,
  invites, tape, backing lane
- `crates/client` — terminal app (`jamjar-client`), `--live` fold
- `crates/desktop` — egui GUI, fold panel, headless probes (own workspace)
- `crates/plugin` — CLAP plugin (REAPER) + the shared DAW session core
- `crates/au` — AUv2 component (GarageBand/Logic) over the same core
- `crates/wasm` — browser-side Opus + envelope codec for the fold
- `crates/clapcheck`, `crates/sim` — headless verification gates
- `tools/macos/` — install / host / reaper / status / doctor + join handler
- `tools/verify_session.py` — session bundle checker
- `docs/` — guide, technical doc, internet guide, LIVE docs, screenshots
