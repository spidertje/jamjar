# jamjar

![jamjar](brand/logo.svg)

Internet jam sessions with per-player multitrack recording. Interval
loop jamming (NINJAM lineage): you play interval N while hearing
everyone's interval N−1 over a shared click grid. Latency stops mattering —
the bar is the buffer — and stems are aligned **by construction**.

Status: P1 — hub + standalone client working. MIT.

## Quick start

```sh
cargo build --release
```

**Linux only (dev container):** `source tools/env.sh` first (local
libopus/alsa in `~/.local`; build with `bash tools/build_local_deps.sh`).
Windows/macOS need libopus available to pkg-config (see below).
Windows: `vcpkg install opus` then `set PKG_CONFIG_DIR` per vcpkg output,
or use WSL/Linux for the first test.

**1. Hub** (any box, needs an open port):

```sh
./target/release/jamjar-hub --addr 0.0.0.0:9443 --dir session1 \
    --token *** --bpm 120 --bpi 8
    # (or set JAMJAR_TOKEN in the environment instead of --token;
    #  without either, the built-in demo key is used and the hub says so)
```

**2. Each player:**

```sh
JJ_TOKEN=*** ./target/release/jamjar-client --name alice \
    --url ws://HUB-IP:9443
    # optional: --in "Focusrite" --out "HD681"   (substring match)
```

You hear click + everyone else's previous interval. Stems land in
`session1/<player>/interval_<N>.wav` exactly grid-aligned; merge per
player or hand to a DAW — `session.json` carries bpm/bpi/t0.

**Requirements per player:** wired internet, 48 kHz-capable device,
closed-back headphones, **never Bluetooth**.

## macOS setup

No Homebrew required:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
bash tools/macos_setup.sh        # builds libopus into ~/.local, sets env
```

then `source tools/env-macos.sh` before cargo commands.

## Layout

- `crates/engine` — grid clock, Opus codec, binary frame protocol,
  stems, click (pure, unit-tested)
- `crates/hub` — WebSocket relay + recorder
- `crates/client` — standalone app (cpal)
- `crates/sim` — headless 3-player integration demo
- `tools/verify_session.py` — session bundle checker (frames + content)
- `PLAN.md` — full phase plan

## Security notes

- The session key is compared in constant time; supply it via `--token`
  or `JAMJAR_TOKEN`. Without one, the hub starts with the built-in demo
  key and prints a warning — never run that beyond a trusted LAN.
- Wire traffic is plain `ws://` (audio is Opus, control is JSON). For
  anything crossing untrusted networks, terminate TLS in front of the
  hub (Caddy/nginx → `wss://` at the clients).
- Player names are validated server-side (1–32 chars, `A-Za-z0-9_-`) —
  they map to stem directories, so separators and traversal are rejected;
  duplicate names are rejected too. Max 16 players per hub.
- Binary frames are schema-checked (magic, version, kind, bounds, payload
  size cap); clients validate the grid announced by the hub.
