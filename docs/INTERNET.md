# Jamming over the internet

One **hub** in the middle; everyone else connects to it. Only the hub needs
to be reachable from the outside — players sit behind whatever NAT they
want. The interval paradigm does the latency work: you always play the
*current* interval and hear everyone else's *previous* one, so a
Riga↔Amsterdam jam stays musical at latencies that would kill a real-time
tool. Practical limit: round-trip time below one interval (2 s at 120
bpm / 4 beats) — even 300 ms RTT is comfortable. The 🎸 fold mode wants
much less RTT than that and degrades gracefully; see
[LIVE-MODE.md](LIVE-MODE.md).

Bandwidth: ~12–16 kbps Opus per player; a 4-person jam is well under
100 kbps up and down. Any home connection handles it.

## The two ports first (this is where everyone trips)

The hub speaks on **two sockets**, and both need to reach the world:

| port | what lives there | env var that tells invites about it |
|---|---|---|
| **9444** (`--http`) | the **site**: dashboard, invite links, join pages, tape, bundles | `JAMJAR_PUBLIC_URL` (e.g. `https://jam.example:9444`) |
| **9443** (`--addr`) | the **carrier**: audio + control (wss), plus the fold relay on `9443/udp` | `JAMJAR_WS_URL` (e.g. `wss://jam.example:9443`) |

When both live behind one reverse proxy on plain 443, a single
`JAMJAR_PUBLIC_URL` covers it (the hint falls out of its host). When the
ports are published directly — the typical LAN/NAS case — **set both**, or
invite links land on the wrong socket. Two symptoms, one cause:

* link opens "unable to connect" → `JAMJAR_PUBLIC_URL` set without a port
  (browser knocked on 443, nobody home),
* "connection was reset" / hub log spams `ws handshake: … No "Connection:
  upgrade"` → a browser was sent to the **carrier** port (9443) instead of
  the site.

The startup log always prints exactly what the hub is announcing.

## TLS

**On by default.** Any non-loopback bind serves **https + wss** with no
setup: the hub mints a private CA + long-lived leaf cert into the data
volume (`tls/`) on first boot and prints the pinning `sha256`
fingerprint. Browsers need encryption anyway — they refuse the microphone
on plain http — so the default is the right thing, and the only cost is
one accepted warning per host. Bandmates who'd rather verify than warn
copy `tls/ca.pem` off the server once and start native clients with
`JAMJAR_CA=/path/to/ca.pem` (also `--ca`); the REAPER/AU plugin reads the
same env var.

A **real certificate** (`--cert/--key`, free via Let's Encrypt) removes
the warning entirely and remains the recommended setup for anything you
invite people to over the open internet:

1. **Get a hostname.** Let's Encrypt needs a domain name — point any
   subdomain you control (`jam.yourdomain.example`) at the hosting
   machine: your public IP (self-hosted, below) or a VPS IP.
   Dynamic IP? Enable the router's DDNS client (OpenWrt: *Services → LuCI
   Dynamic DNS*) and CNAME your subdomain to the DDNS name.
2. **Certificate.** With a dynamic IP, HTTP-01 validation is flaky — use
   DNS-01 (needs no inbound port at all):

   ```sh
   sudo certbot certonly --manual --preferred-challenges dns \
        -d jam.yourdomain.example
   ```

   (or a certbot DNS plugin for your registrar, then unattended renewal:
   `certbot renew --deploy-hook "systemctl restart jamjar-hub"`).
   Certs land in `/etc/letsencrypt/live/jam.yourdomain.example/`.
3. **Hand them to the hub** (`--cert fullchain.pem --key privkey.pem`).

**Behind a reverse proxy** (Caddy/nginx terminating TLS): turn the hub's
own TLS off — `--insecure` / `JAMJAR_SELF_SIGNED: "0"` — and set
`JAMJAR_PUBLIC_URL` to the public origin. Wss flows through the proxy;
native clients' UDP fold cannot (QUIC-era caveat of any proxy): they fall
back to the WS carrier automatically, and browser fold always rode WS
anyway. Direct UDP to the carrier port is still the best fold connection
if you can forward it alongside.

## Option A — self-host at home (keeps data home, free)

The hub runs on a LAN server; the router forwards ports.

1. Cert setup above (DNS-01 plays nicely with dynamic IPs).
2. **Port forward** on the router: WAN **TCP 9443 → server:9443**,
   **TCP 9444 → server:9444**, and **UDP 9443 → server:9443** (fold —
   optional but nice).
3. Start the hub bound to `0.0.0.0` and tell it its outside identity:

   ```sh
   jamjar-hub --addr 0.0.0.0:9443 --http 0.0.0.0:9444 --dir /var/lib/jamjar \
     --cert /etc/letsencrypt/live/jam.yourdomain.example/fullchain.pem \
     --key  /etc/letsencrypt/live/jam.yourdomain.example/privkey.pem \
     --public-url https://jam.yourdomain.example:9444 \
     --ws-url   wss://jam.yourdomain.example:9443
   ```

   Session key via `JAMJAR_TOKEN` env (or `--token`); the built-in demo
   key is for LAN demos only. With a plain `https://jam.yourdomain.example`
   (443) proxy in front, both URL flags drop their `:port` parts.

## Option B — small VPS (~€5/month, zero home-network config)

Any 1 vCPU / 512 MB box — a jam uses kilobits, not gigabytes. The machine
has a **static public IP**, so DNS never goes stale and you never touch
your home LAN:

```sh
apt install certbot
certbot certonly --standalone -d jam.yourdomain.example   # HTTP-01, port 80 free briefly
# copy the hub binary (or use the Docker image), same flags as above
```

Everything else — flags, join flow, systemd unit — is identical.

## Docker (either option)

Prebuilt image, published on every push to main and per version tag:

```sh
docker pull ghcr.io/spidertje/jamjar-hub:latest   # or: docker build -t jamjar-hub .
```

(The image package inherits this repo's visibility; flip the `jamjar-hub`
package to **public** on GitHub if bandmates should pull it themselves.)

A commented `compose.yaml` ships at the repo root — `docker compose up -d`
after setting `JAMJAR_TOKEN`. The internet-facing equivalent of it:

```sh
docker run -d --name jamjar-hub --restart unless-stopped \
  -p 9443:9443 -p 9443:9443/udp -p 9444:9444 \
  -v jamjar-data:/data \
  -v /etc/letsencrypt:/etc/letsencrypt:ro \
  -e JAMJAR_MODE=both \
  ghcr.io/spidertje/jamjar-hub:latest \
    --cert /etc/letsencrypt/live/jam.yourdomain.example/fullchain.pem \
    --key  /etc/letsencrypt/live/jam.yourdomain.example/privkey.pem \
    --public-url https://jam.yourdomain.example:9444 \
    --ws-url   wss://jam.yourdomain.example:9443
```

Container notes: the runtime user is uid **10001** — named volumes just
work; for a bind mount, `chown 10001 <dir>` first. `9443/udp` maps the
fold relay; skip it and native clients just ride the WS carrier (works,
slightly more jitter). Optional env: `JAMJAR_TG_TOKEN`/`JAMJAR_TG_CHAT`
(invites auto-posted to the band's Telegram chat),
`JAMJAR_MAIL_KEY`/`JAMJAR_MAIL_FROM` (email invites; `JAMJAR_MAIL_API`
overrides the Resend-compatible base URL for self-hosted gateways).

## Sharing a jam — invite links, not strings

The old "send URL + token in the group chat" works, but invites are the
point: one per person, locked to a name, used once, expiring, revocable,
and they carry their name all the way to the client — nobody types a
password or a port. Mint one on the dashboard (unlock with the host key
top-right, type a name) and share via copy / WhatsApp / QR / native share
/ email / Telegram push. On a `both` hub the invite carries **both** play
links, labeled.

Direct connection strings remain for scripted/native players:

```sh
# terminal client (record or fold)
JAMJAR_TOKEN=*** ./target/release/jamjar-client --name alice --url wss://jam.example:9443
# the macOS DAW plugins read ~/.jamjar/config.env — filled by the join
# handler when someone clicks the invite's Open in REAPER button.
```

Player names are unique per session (they name the stems). After the jam,
`jamjar-pkg <session dir>` (or the dashboard button) produces the zip:
aligned stems + click + mixdown + REAPER project; the tape
(`/tape/<session>`) plays it back in the browser meanwhile. On a hub
with `--live-tape` (or `JAMJAR_LIVE_TAPE=1`) live fold rooms are kept
the same way — one `tape.wav` per member under `live-<millis>/`,
rehearsal-grade alignment.

## Abuse defences (built in)

An open port gets: failed key/invite attempts rate-limited **per IP** (8
failures/minute starts a 30-second block that doubles on repeat; a success
clears it), handshakes timing out after 10 s, at most 64 concurrent
connections per IP, schema-checked binary frames, and constant-time key
comparison. Behind a reverse proxy all clients share the proxy's IP — set
`max-conn`/rate rules there too if you expect strangers. Kicking is
instant and shows the player the host's reason.

## API surface (for tinkering)

```
GET  /                    session browser (guest view; key page when private)
GET  /api/state           JSON: live room, sessions, mode, ws address
                          (session index only with ?t=<key> when private)
GET  /join?u=..&t=..&n=.. bandmate setup page behind a record invite
GET  /jam?u=..&t=..&n=..[&m=jam|record]   the play page (two-card picker on `both`)
GET  /tape/<session>      tape review page (needs ?t=<key> when private)
GET  /bundle/NAME         zip bundle (packaged on demand; key when private)
GET  /preview/NAME        mixdown.wav (key when private)
POST /api/invite          {key,name,hours?} -> one-use code + link(s)
POST /api/revoke          {key,code}
POST /api/kick            {key,name}
POST /api/email           {key,code,to}  (with mail key configured)
POST /api/mix             {name,...}     per-name mixer memory (no key)
POST /api/backing/*       backing lane (host key)
```

## Who may hear the recordings

An internet-exposed hub is an invitation-only club, and the **privacy gate**
keeps it that way: on any non-loopback site bind it is ON by default (mirrors
the TLS rule). Recordings (`/bundle`, `/tape`, `/preview`, the tape data API)
and the session index then require the session key as `?t=`, which every
invite link already carries; anonymous visitors get the live room view and a
key page — never the library. Override with `JAMJAR_PRIVATE=0` (env) or
`--private` / `--public` (flags) only when you want an open jukebox. The live
fold/join path is unaffected: players prove the key in their join message.

## Tape retention

Finished recordings accumulate until you say otherwise. Set
`JAMJAR_KEEP_SESSIONS=N` to keep only the newest N finished session folders
per library root: the hub prunes the rest when a room empties and once at
startup, and never touches the live session. Unset (default) keeps
everything.

## Troubleshooting

| Symptom | Likely cause |
| --- | --- |
| `Connection refused` | Port forward missing, or hub bound to `127.0.0.1` — must be `0.0.0.0` for outside play |
| "unable to connect" on an invite link | `JAMJAR_PUBLIC_URL` missing or without the site port — links point at 443 |
| Connection reset; hub logs `No "Connection: upgrade"` | Someone opened the **carrier** (9443) in a browser — the site is 9444 |
| TLS name warning despite a real cert | cert doesn't cover the hostname typed; check `-d` vs URL |
| Joins rejected | Wrong token, name already taken, or invite spent/expired |
| Fold choppy only on one member's uplink | That pipe is the problem; the fold's jitter readouts name who; UDP may be dead behind their NAT (WS fallback has more jitter) |
| Everyone drifts | Impossible by design (hub owns the grid) — but check NTP on player machines |
