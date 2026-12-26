# jamjar — player's & host's guide

For **musicians**, not programmers. If you can click a link and press play,
this guide is for you. (Curious how it works under the hood?
[The technical doc](TECHNICAL.md).)

---

## What jamjar is

jamjar lets your band play together over the internet in real time — **but
differently than a video call**. Everyone hears the same shared click, and
each person hears everyone else's **previous bar** while playing the current
one. Distance stops mattering: your friend on the other side of the country
locks into your groove exactly as well as your friend next door.

And when you're done, the jam is already recorded: **one track per player,
perfectly aligned**, ready to mix. No "re-record the take because the
connection glitched".

**What you will hear:** click + your bandmates, one bar behind.
**What you will NOT hear:** yourself (you hear yourself in your headphones,
through your instrument — the point is there's no echo or double).

![you always hear the previous bar](img/grid-timing.svg)

## Before you start — 60-second checklist

- 🎧 **Closed-back headphones** (earbuds fine). Not speakers — your mic
  shouldn't catch the others and send them back around.
- 🚫 **Never Bluetooth** audio. It adds 100–300 ms of its own delay. Wired
  headphones or an audio interface, always.
- 🌐 Wired internet (Ethernet) strongly preferred for the host; Wi-Fi works
  for players.
- 🎛️ A DAW: **GarageBand, Logic, REAPER** — or jamjar's own standalone app
  (no DAW at all).

---

## You're playing (the normal case)

Your host will send you a **join link**. That's it. That's the setup.

### Mac + GarageBand / Logic (once, ~5 minutes)

1. **Install the jamjar instrument once** (needs one copy-paste; the host
   usually does it for the band's machines, or follow the
   [README install box](../README.md#garageband--logic-audio-unit) — it's a
   one-time thing, like installing any instrument plugin).
2. **Click the join link** your host sent. A page opens — the link stores
   your session settings quietly in the background.
3. **Open GarageBand**, create an **Audio Track**, click the plugin/FX list
   → Audio Units → Effects → **jamjar**.
4. Set the project tempo to the session tempo the host mentions (usually
   120), put on headphones, hit **record**.

That's it. You'll hear the click and the others; you play to the click.

### Mac + REAPER (once)

Same flow, even smoother: after installing the free join handler once (the
join page shows a single copy-paste line for it), clicking
**Open in REAPER** on your invite writes your settings **and launches
REAPER** already connected. Add jamjar to a track, record, play.

### Windows / Linux / no DAW

Use jamjar's **standalone player** — the host's join page has your exact
one-line command with your name already filled in. Paste it once into a
terminal and you're in the jam (headphones on).

### During the jam

- **Too loud / too quiet?** jamjar has two knobs: **Click** and
  **Others**. GarageBand shows them when jamjar is the selected plugin;
  REAPER automates them like any FX.
- **Don't hear anyone?** Everyone must be *playing* — you only hear audio
  your bandmates actually send. Check section "If something's wrong".
- **Stop/start freely.** Your quiet bars are just silence in your track.
  Nobody's jam breaks if you drop out.

### Why do I hear everyone one bar late?

Because that's the trick that makes this work. A bar of "buffer" swallows
any internet delay up to several hundred milliseconds. Musically it feels
like playing with a very precise echo section, and your brain adopts the
shared click within a minute. Players who've done it describe the first jam
as "weird for eight bars, then it just works".

---

## You're hosting

One person runs the **hub** — the shared clock, mixer, and recorder. It runs
on any computer, ideally the one with the best (wired) connection.

### Start a session (Mac — two commands, once each)

```sh
git clone https://github.com/spidertje/jamjar.git
cd jamjar
tools/macos/jamjar install   # one-time build
tools/macos/jamjar host      # starts the session + opens the dashboard
```

`jamjar host` keeps the hub running in the background (stems and logs under
`~/.jamjar/`) and opens the dashboard in your browser. (Linux/Windows
hosts: run `jamjar-hub` with a folder plus `--http` — the join page shows
exact commands for everyone.)

### Invite your band

In the dashboard:

1. Enter your **host key** top-right (once; only your browser remembers it).
2. Click **New invite**, type the player's name, get their **join link**.
3. Get it to them however the band talks: press **WhatsApp** (a chat opens
   with the message already written), **scan the QR code** with a phone
   across the room, or **Share…** on your phone. If the host set up
   **Telegram push** on the hub, you don't even send it — the link lands in
   the band's Telegram chat the second you mint the invite.
4. Each link works for **that name only, once**, and expires on its own.
   Lost link? Revoke it, mint a new one.

No one types a password, a port, or an IP. Ever.

### Running the jam

- The dashboard's live room shows who's connected.
- Someone derailing the song? **Kick** — their plugin stops immediately
  (and their recorded track stays intact up to that point).
- Everyone presses play whenever; the click is the conductor.

### After the jam — your recording is already there

The dashboard lists the session with its length — press ▶ for an instant
**mixdown preview**, or **Download bundle (.zip)** for:

- one **audio track per player**, perfectly aligned (missed bars are
  silence, nothing drifts),
- the **click** track,
- a **mixdown** you can text anyone,
- a **REAPER project** that opens with the whole jam laid out.

Hand it to whoever mixes. That's the whole pipeline.

### Playing with someone far away? (internet, not just LAN)

Out of the box the hub is fine on your home network. To play across the
internet properly (encrypted), set up a free Let's Encrypt certificate —
the [internet guide](INTERNET.md) walks through the home-router setup and
the cheap-VPS option. Same flow afterwards for everyone.

---

## Choosing what jamjar hears (your input)

- **In REAPER / GarageBand / Logic:** jamjar sends **whatever your track
  receives** — pick it in the track's input menu. Built-in microphone,
  interface mic, guitar straight into an interface, even a software
  instrument on that track. Stereo sources are folded to mono (you jam as
  one stem).
- **Standalone player:** your computer's **default input** is used
  automatically — which usually means "the microphone you just plugged in".
  Want another one? The player **asks you to pick from a numbered list**
  the first time you start it in a terminal (Enter keeps the default).
  Running it non-interactively? Add the device: `--in "Focusrite"` (a word
  from the name) or `--in 2` (from `jamjar-client --devices`).
- **What lands in your recording** is exactly what the input hears: your
  voice/instrument only — never the click or your bandmates.

Best practice: one mic or instrument per player, gain set on your interface
(or in OS input settings), headphones wired. The built-in mic works in a
pinch, but it can catch a little click bleed from your headphones — an
interface input gives you clean stems and volume control.

---

## If something's wrong

| What you see/hear | What to do |
|---|---|
| No click, no others in the DAW | You're not connected: click your join link **again**, then restart the DAW (it reads the join settings at startup). |
| Click, but no bandmates | Nobody else is transmitting (silent = nothing to hear), or they joined after you started listening — press stop/play. Still nothing? Ask the host if you appear in the dashboard. |
| Everyone sounds like a robot / dropouts | Usually Bluetooth (never) or Wi-Fi congestion. Cable up, retry. Host's upload needs ~100 kbit/s **per player**. |
| Invite says already used / expired | It's one-use by design — the host mints a fresh one in seconds. |
| "Name taken" | Someone joined with your name; the host can kick them or you pick another name. |
| Plugin not in the GarageBand/REAPER list | The host runs the install once (it self-checks with Apple's `auval` / REAPER's scan). Then restart the host app. |
| It cuts out when your laptop sleeps | Wake it; jamjar reconnects on its own. Long jams: disable sleep. |
| Host's machine needs a health check | `tools/macos/jamjar status` (Mac) prints exactly who's loaded, connected, sending, hearing. |

**The golden rule when debugging: headphones wired, Bluetooth off, host
dashboard open.** Nine of ten problems are Bluetooth.

## Quick FAQ

**Do I need an account? Any cloud?** No. Sessions live on the host's
computer. Nothing leaves except your audio, to your bandmates.

**Is everything recorded?** Yes, all players' tracks, on the host machine —
which is also why you only join jams you're meant to be in.

**How much internet?** Roughly 100 kbit/s each way per player. A phone
hotspot works in a pinch (wired headphones!).

**Different DAWs in the same jam?** Absolutely. REAPER on one side,
GarageBand on the other, someone on the standalone app — the hub doesn't
care, and the stems still line up.

**Tempo?** The session has one tempo, set when the host starts it. Keep
your project's tempo the same and everything is perfect.

**Can I use my mic AND jamjar?** jamjar sends what's on your track —
mic into your DAW works like any input; just don't let the click bleed into
it (headphones, again).
