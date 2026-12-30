# LIVE-WIRE — the jam (live fold) transport contract

Slice 1 of `docs/LIVE-MODE.md`, as built. This file is the contract;
hub, TUI, desktop and the browser client all implement exactly this and
nothing else. Anything here changed = bump `V`.

## Session model

The hub hosts one room type: `--mode grid` (default, everything as
before) or `--mode jam` (live fold, ephemeral — no stems, no intervals,
no click). `Welcome` carries `mode: "grid" | "jam"`; clients switch
their audio path on it. Jam sessions broadcast `bpm` only as flavour
(buffer recommendations); nothing is quantised.

## Codec

Opus, 48 kHz **mono**, 20 ms frames — but a single frame per packet
(no interval packing), **CBR** at the announced bitrate (default 64k,
`--bitrate` works as usual), signal=music, FEC off in slice 1.

## Cryptography

AES-256-GCM, one random key per hub boot, delivered to every member in
`Welcome.live_key` (64 hex chars). It is NOT derived from the session
token: invite-code joiners never learn the room token, so derivation
would lock them out. WSS protects it at delivery — the grid path ships
its audio unencrypted on the same channel, so this can only be stricter
than the status quo. Per sender, a random 4-byte `salt` (fixed at sender start)
composes the 12-byte GCM nonce together with the 8-byte sequence:

```
nonce = salt(4) || seq_be(64)
```

Receiver keeps the highest accepted `seq` per source and rejects
anything at-or-below it plus a 256-packet replay window — out-of-order
within the window is accepted (GCM tag is the integrity check either
way). Browser UDP is relayed over WS binary frames; the envelope below
is identical on both carriers, so upgrading the browser to WebTransport
datagrams later is glue-only.

## Wire packet (UDP payload or WS binary message, identical)

```
offset  size  field
0       1     V = 0x01
1       4     salt
5       8     seq, big-endian, starts at 0 per sender
13      n     ciphertext of the Opus payload
13+n    16    GCM tag (AES-GCM, AAD = the 13 header bytes)
```

No player name on the wire: identity is bound at signalling time
(WS join) and the hub relays **with attribution** (it appends its own
`name:` prefix only in the WS carrier — see relay); UDP receivers
learn `salt -> name` from the roster message. A packet whose salt is
unknown or whose tag fails is dropped silently and counted as
`auth_drop`.

## Signalling (reuses the existing WS)

* `Join { room, name, live: true }` — same message, `live` tells the
  hub this socket wants the fold. Hub replies `Welcome { mode: "jam",
  bitrate, ... }` (grid fields `t0_millis/bpm/bpi` still present; the
  jam clients ignore them).
* Hub -> everyone: `LiveRoster { peers: [{name, salt}] }` on join/leave
  — this is how UDP receivers map salt to a display name.
* Presence, RTT (`Ping/Pong`) and the `Stats`/`RoomStats` board run
  unchanged; live clients report `heard/sent/dropouts` from the delay
  lines (`heard` = frames rendered, `dropouts` = buffer underruns) and
  additionally `buf_ms` per source in the `Stats` message's `rtt_ms`
  companion... **slice 1 keeps `Stats` wire-compatible**: live clients
  send the same `Stats {sent, heard, dropouts, rtt_ms}`; per-source
  buffer depth is a purely local display value.
* Browser live frames ride WS as `Message::Binary(<packet>)`.

## The tape lane (`--live-tape`, optional, off by default)

When the hub keeps a rehearsal tape, each member also uploads **its own
capture** so the room can review it afterwards. This does not touch the
fold's cryptography — the hub still never sees anyone else's audio:

* `Welcome.live_tape: {session, token}` — the hub announces the tape
  session. `token = SHA-256(live_key, "tape" | session | name)`: a
  capability derived from the session key that binds one member to its
  own lane; the hub checks it per chunk and cannot read any audio.
* `tape_open {session, token}` → hub: `tape_ready` (REC badge lights) or
  `tape_error {why}` (lane full, forged cap, disk).
* Upload frames ride the same WS as `Message::Binary(JTP1 chunk)`:
  `JTP1 | u8 name_len | name | u64le started_ms | u16 n | (u64 hub_ms,
  u16 len, opus frame) * n`. `hub_ms` is the sender's best guess of the
  hub clock (re-anchored on every `Pong`); the writer places each frame
  on absolute 20 ms slots, so a dropout stays **silence**, never a
  left-shift. `tape_closed` flushes and finalizes the wav header.
* On disk, beside the hub dir like any other session:
  `live-<millis>/<member>/tape.wav` (PCM16 mono 48 kHz) + `session.json`
  with `"mode": "live"`. `/tape/<session>` plays the takes side by side;
  `/bundle/<session>` zips `stems/ + mixdown.wav + README.txt`.
* The room-empty rule: when the last fold member leaves, the session
  rotates — the next jam gets a fresh `live-<millis>` directory.

## Timing / delay lines

Per remote source: a ring buffer fed by the net/decode thread, drained
by the audio callback (single mutex held only for memcpy-sized work —
never allocate, never block). Target depth `L` ms (client
`--live-buffer`, default **60**, range 20–200). Underrun -> render
silence + `dropouts++` (grow by 20 ms, max 200, and mark the source
`bloomed` in the UI — manual reset only). Overrun (buffer exceeds
`L + 100` ms because the sender stalled) -> drop oldest frames,
`trim++`.

## Delay display (the honest sum, all passive)

```
~total  = buf(actual ring fill) + rtt/2 + dev_in + dev_out
```

* `buf` read live from the ring (atomic or under the short lock).
* `rtt` from the existing clock-sync pings — display with `~`.
* `dev_in/dev_out` from cpal device latency hints at stream open,
  0 when the API reports nothing; shown only when known.
* One-way network jitter: EWMA of |Δinter-arrival − 20 ms|, shown as
  `jit`; it is what tells a player whether to raise the buffer.

## Mode matrix (slice 1)

| pair | carrier | encrypted |
|---|---|---|
| desktop/tui <-> desktop/tui | UDP (hub relay, addr learned from first valid packet) | yes |
| browser <-> anyone | hub relayes same packet over WS binary | yes |
| any <-> grid session | impossible — different room type | — |

Firefox gets live (WS carrier); WebTransport datagrams are slice 2.
Nothing about recording, invites, TLS or auth changes: jam rooms use
the same session token and the same invite pages.