# Jamming over the internet

One **hub** in the middle, everyone else connects to it. Only the hub needs
to be reachable from the outside; players sit behind whatever NAT they want.
The interval paradigm does the latency work: you always play the *current*
interval and hear everyone else's *previous* one, so a Riga↔Amsterdam jam
stays musical at latencies that would kill a real-time tool. Practical
limit: round-trip time should stay below one interval (2 s at 120 bpm / 4
beats) — even 300 ms RTT is comfortable.

Bandwidth: ~12–16 kbps Opus per player; a 4-person jam is well under
100 kbps up and down. Any home connection handles it.

> **Never run plain `ws://` on the open internet** — the session key and
> your audio would travel unencrypted. The hub warns when you bind a
> non-loopback address without `--cert/--key`.

## 1. Get a hostname (both options need one)

Let's Encrypt needs a domain name. Pick any domain you control (a few € a
year) and point a subdomain at the machine that will host the hub:

- **jam.yourdomain.example → your public IP** (self-hosted, option A)
- **jam.yourdomain.example → VPS IP** (option B)

## Option A — self-host at home (keeps data home, free)

The hub runs on your LAN server; the OpenWrt router forwards one port.

1. **Dynamic DNS.** If your ISP gives a dynamic IP, enable the DDNS client
   on the router (OpenWrt: *Services → LuCI Dynamic DNS*, or run `ddclient`)
   and use the DDNS hostname instead of a domain, or point your domain's
   record at the DDNS name via a CNAME.
2. **Certificate.** With a dynamic IP, HTTP-01 validation is flaky; use
   DNS-01 (works without *any* inbound port for the cert step):
   ```sh
   sudo certbot certonly --manual --preferred-challenges dns \
        -d jam.yourdomain.example
   ```
   (or a certbot DNS plugin for your registrar — then it renews
   unattended: `certbot renew --deploy-hook "systemctl restart jamjar-hub"`).
   Certs land in `/etc/letsencrypt/live/jam.yourdomain.example/`.
3. **Router port forward** on the OpenWrt box: WAN TCP **9443 →
   192.168.55.<server>:9443**. (Router admin is yours; the owctl UI can
   watch the WAN but the forward is a one-time LuCI change.)
4. **Start the hub** (binary or Docker below), bound to 0.0.0.0:

   ```sh
   jamjar-hub --addr 0.0.0.0:9443 --dir /var/lib/jamjar \
     --cert /etc/letsencrypt/live/jam.yourdomain.example/fullchain.pem \
     --key  /etc/letsencrypt/live/jam.yourdomain.example/privkey.pem
   ```
   Set the session key via `JAMJAR_TOKEN` env (or `--token`); the built-in
   demo key is for LAN demos only.

## Option B — small VPS (~€5/month, zero home-network config)

Any 1 vCPU / 512 MB box (Hetzner CX/CPX, Netcup, …) — a jam session uses
kilobits, not gigabytes. The advantage is that the machine has a **static
public IP**, so DNS never goes stale, and you never touch your home LAN.

```sh
apt install certbot
certbot certonly --standalone -d jam.yourdomain.example   # HTTP-01, port 80 free briefly
# copy the hub binary (or use the Docker image), same flags as above
```

Everything else — flags, join info, systemd unit — is identical. The
systemd unit below ships the cert paths as a template.

## Docker (either option)

Prebuilt image (published on every push to main, and per version tag):

```sh
docker pull ghcr.io/spidertje/jamjar-hub:latest   # or: docker build -t jamjar-hub .
```

(The image package inherits this repo's visibility; flip the `jamjar-hub`
package to **public** on GitHub if bandmates should be able to pull it.)

Internet-facing jam:

```sh
docker run -d --name jamjar-hub --restart unless-stopped \
  -p 9443:9443 -p 9444:9444 \
  -v jamjar-data:/data \
  -v /etc/letsencrypt:/etc/letsencrypt:ro \
  -e JAMJAR_TOKEN=<session-…e> \
  ghcr.io/spidertje/jamjar-hub:latest \
    --cert /etc/letsencrypt/live/jam.yourdomain.example/fullchain.pem \
    --key  /etc/letsencrypt/live/jam.yourdomain.example/privkey.pem \
    --public-url https://jam.yourdomain.example
```

**Address announcing.** Invite links carry the address players should reach
(`u=` in the link). It defaults to the bind address — which on a VPS is
`0.0.0.0` and therefore useless. Give the hub a `--public-url` (as above) and
links advertise `yourdomain:9443` instead; if a reverse proxy terminates wss
somewhere else, be explicit with `--ws-url host[:port]` / `JAMJAR_WS_URL`.
The startup log always prints what is being announced.

**No domain yet? Nothing to do — it's the default.** Any non-localhost bind
serves **https + wss**: the hub generates a private CA + 390-day leaf cert
on first boot into the data volume (`tls/`). Browsers need this anyway —
they refuse the microphone on plain http. The browser shows the expected
one-time warning — the log prints the `sha256` fingerprint to pin
against. Players who'd rather verify than warn copy `tls/ca.pem` off the
server once and start their client with `JAMJAR_CA=/path/to/ca.pem` (also
`--ca`); the REAPER/AU plugin reads the same env var. Turn TLS off with
`--insecure` (or `JAMJAR_SELF_SIGNED=0`) for a trusted-LAN demo or when a
reverse proxy terminates TLS for you. A real certificate (`--cert/--key`,
free via Let's Encrypt) remains the zero-warning option — self-signed is
the fast path, not the final one.

The container serves **audio on 9443** (wss with certs) and the **session
browser on 9444** — forward/firewall both. The runtime user is uid
**10001**: named volumes just work; for a bind mount, `chown 10001 <dir>`
first. Add `--tg-chat`/`--tg-token` (or the `JAMJAR_TG_*` env) for Telegram
invite push. There is a commented `compose.yaml` at the repo root for the
same thing: `docker compose up -d`.

**Email invites:** start the hub with `--mail-key` + `--mail-from` (env
`JAMJAR_MAIL_KEY`/`JAMJAR_MAIL_FROM`) and every invite dialog grows an
"email invite" field: the hub POSTs the one-use link through a provider
API — default **Resend** (`https://api.resend.com/emails`, free tier is
plenty for a band; the key is a token from their dashboard). Point
`--mail-api` (env `JAMJAR_MAIL_API`) at any service whose endpoint takes
the same JSON (`from`, `to`, `subject`, `text`) to swap providers. The
send waits briefly for the provider and reports sent/failed right in the
dialog; a dead provider never blocks the invite itself — the link is always
still on the dashboard.

## Sharing a jam

A jam is fully described by two strings:

```
URL:   wss://jam.yourdomain.example:9443
Token: <your session key>
```

Send them to the band. Each player then:

- **In REAPER (macOS controller):** `jamjar reaper --url wss://… --token ***
  — launches REAPER with the plugin pointed at the hub.
- **Standalone client:** `jamjar-client --name bob --url wss://… --token ***
- **Windows:** same flags on the plugin/client builds.

Player names must be unique per session (they name the stems). The hub
records every interval; after the jam, `jamjar-pkg <session dir>` produces
the zip bundle with aligned stems + click + REAPER project.

## The session browser (web UI)

Add `--http 0.0.0.0:9444` (and forward/serve that port the same way as
9443) and the hub serves a session browser — live players, recorded
sessions, mixdown previews, one-click bundle downloads. With `--cert`/
`--key` it is HTTPS on the same certificate. The page itself **never
displays the session token**. Host actions (invite, revoke, kick) are
POST endpoints gated on the host key sent by *your* browser — guests
without it can only browse, so forwarding 9444 is safe to hand to bandmates.

The hub ships with basic abuse defences for an open port: failed key or
invite attempts are rate-limited **per IP** (8 failures in a minute starts
a 30-second block that doubles on repeat; a success clears it), handshakes
time out after 10 s, and each IP gets at most 64 concurrent connections.
Behind a reverse proxy all clients share the proxy's IP — set
`max-conn`/rate rules there too if you expect strangers.

Best practice for joining people over the internet: create a **one-use
invite** per person instead of sharing the session key. The invite page
offers **Open in REAPER** for players who installed the macOS join handler
(`tools/macos/install-join.sh`, or `tools/macos/jamjar join-app`): one click
stores the session in `~/.jamjar/config.env` and launches REAPER — no
terminal anywhere in the player's flow. If an invite link
leaks it joins exactly one player under one name and self-destructs; you
can revoke it before that even. Kicking is instant: the player gets a Kick
message and their client exits with the reason.

```
GET  /                session browser
GET  /api/state       JSON (live room + sessions on disk + ws address)
GET  /join?u=..&t=..&n=..   bandmate landing page for an invite link
GET  /bundle/NAME     zip bundle (packaged on demand)
GET  /preview/NAME    mixdown.wav
POST /api/invite      {key,name,hours?}  -> one-use code + join link
POST /api/revoke      {key,code}
POST /api/kick        {key,name}
```

## Troubleshooting

| Symptom | Likely cause |
| --- | --- |
| `Connection refused` | Port forward missing / hub bound to 127.0.0.1 — must be `0.0.0.0:9443` |
| TLS error about certificate | Cert doesn't cover the hostname you typed; check `-d` name vs URL |
| Hub warns `plain ws://` | Forgot `--cert/--key` — audio in the clear, fix before inviting anyone |
| Joins rejected | Wrong token, or name already taken in this session |
| Everyone drifts | Impossible by design (hub owns the grid) — but check NTP on player machines |
