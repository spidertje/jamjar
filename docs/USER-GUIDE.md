# jamjar — player's & host's guide

For **musicians**, not programmers. If you can click a link and press play,
this guide is for you. (Curious how it works under the hood?
[The technical doc](TECHNICAL.md).)

---

## What jamjar is

jamjar lets your band play together over the internet — in one of **two
modes**, and the band picks one before you start:

- 🎙 **Record a song** — everyone plays to a shared click and hears
  everyone else's *previous bar*. Distance stops mattering entirely, and
  when you stop, the jam is already recorded: **one track per player,
  perfectly aligned**, ready to mix. This is the mode for songs you want
  to keep.
- 🎸 **Jam live** — everyone hears everyone with only a few tens of
  milliseconds of delay, like a foldback monitor. Great for rehearsing and
  writing together. **Nothing is recorded** — by design, not by accident.

On most hubs the player's page shows exactly these two big cards. Pick the
one the band agreed on. If your hub only runs one mode, you won't see a
choice — you're simply in that mode, and the page says which.

**In record mode, what you hear:** click + your bandmates, one bar behind.
**What you never hear:** yourself — you hear yourself in your headphones,
through your instrument. That's the point: no echo, no double.

![you always hear the previous bar](img/grid-timing.svg)

---

## Before you start — 60-second checklist

- 🎧 **Closed-back headphones** (earbuds fine). Not speakers — your mic
  shouldn't catch the others and send them back around.
- 🚫 **Never Bluetooth** audio. It adds 100–300 ms of its own delay. Wired
  headphones or an audio interface, always.
- 🌐 Wired internet (Ethernet) strongly preferred for the host; Wi-Fi works
  for players.
- 🎛️ A device: a **phone or laptop browser** is enough. DAW (GarageBand,
  Logic, REAPER) and jamjar's own apps are for when you want more.

---

## You're playing (the normal case)

Your host sends you a **join link**. That's the entire setup. The link is
one-use and locked to your name — if it leaks, it burns itself out after
one player; lost it? One tap and the host has a fresh one.

### Any phone / tablet / laptop — the browser (zero install)

1. Open the link. Allow the **microphone** when the browser asks (the page
   reminds you: headphones on first).
2. You land on the two cards — tap **🎸 Jam live** or **🎙 Record a song**
   (agree with the band!), then press the big Join button.
3. Play. That's it.

The page is a full mixer at your ears while you play:

- a row per bandmate: **volume, pan, mute**;
- a **reverb send** — listener-side only, others still hear you dry;
- a **noise gate** so room bleed stays off your recording (record mode);
- a **network footer**: your round-trip time and each bandmate's, with a
  dropout tally when someone's pipe goes bad.

Your mix is remembered by the hub **under your name** — sit down at your
bandmate's laptop and your levels are already there. In 🎸 live mode the
same page folds the band with per-source **buffer / jitter** readouts, and
grows a buffer instead of stuttering if a burst arrives rough (one-click
reset when you want it tight again).

### Mac + REAPER (once, then zero-terminal forever)

1. The join page shows a one-line install for the free **join handler**
   (`curl … | sh`). Run it once.
2. From then on: click your invite link → **Open in REAPER**. Your session
   settings are written and REAPER launches already connected.
3. Insert a track, FX → type `jamjar` → Add. Set the project tempo to the
   session tempo (the host says; default 120). Press play.

The jamjar FX bridges any project sample rate (44.1 kHz GarageBand/Logic,
96 kHz sessions…) to the hub's 48 kHz grid automatically — resampling
happens inside the plugin, the grid stays exact.

### Mac + GarageBand / Logic (once)

GarageBand and Logic load Audio Units, so jamjar ships one — the host
installs it once for the band's machines (the
[README's AU box](../README.md) has the two commands). Then: click your
join link first, open GarageBand, create an **Audio Track**, add jamjar
from the Audio Units → Effects list, set the project tempo to the session
tempo, record, play.

One honest v1 limitation: the AU follows **jamjar's own click**, not
GarageBand's transport. Play along to the click you hear — it's the
authority for the recording grid either way, so your stems still line up
with everyone else's.

### The jamjar app (macOS · Windows · Linux — no DAW needed)

Grab it from the
[latest release](https://github.com/spidertje/jamjar/releases/latest) — or
use the download link on your invite page, which fills in the join line for
you anyway.

**Windows:** download `jamjar-windows.zip`, unzip, run **jamjar-desktop.exe**.
Windows may warn "unknown publisher" (nobody paid Microsoft for a signature):
**More info → Keep**, and that's the last time you'll see it.

**Linux:** download `jamjar-linux.tar.gz`, unpack, run **./jamjar-desktop**.

**macOS — one-time first run:** jamjar is signed by hand (ad-hoc), not
notarized, so Gatekeeper stops the very first launch. That's an approval
Apple asks paid developers for, not a problem with the app. Once and never
again:

1. Double-click **jamjar-desktop.app**. macOS says
   *"jamjar-desktop" can't be opened because Apple cannot check it for
   malicious software* → click **OK**.
2. Open **System Settings → Privacy & Security**, scroll to the bottom:
   *"jamjar-desktop" was blocked from use because it is not from an
   identified developer* → click **Open Anyway** → confirm.
3. The window opens for real — and from then on double-clicking just works.

(On macOS 14 and older, the same one-time approval is **right-click the app
→ Open → Open**.)

![the jamjar window app before joining](img/macos-app-connect.png)

Fill in url / key / name from your invite — or paste the invite page's
copy-button line, which opens the app already joined. Headphones on, press
**Join**; "in the room" shows everyone with a live RTT pill (green ≤ 150 ms)
and heard/sent/drop counts:

![two players in a room, both transmitting - the mixer slider and m/s sit on the other player's row](img/macos-app-injam.png)

### Windows / Linux — terminal (or build the app from source)

**Building from source** (`crates/desktop`, see README) is only interesting
if you want a patched build; everyone else should use the download above.

**Terminal**:

```sh
jamjar-client --name alice --url wss://HUB:9443
# the session passphrase travels in the environment, never on the
# command line:  JAMJAR_TOKEN=<what the host set>  jamjar-client …
# first run shows a numbered mic picker — Enter keeps the default;
# or pick explicitly: --in "Focusrite" / --in 2  (see --devices)
```

You hear click + everyone else's previous bar; your stem lands on the host.
`--live` switches you into the fold on a live room.

### During the jam (any client, record mode)

- **Too loud / too quiet?** jamjar has two knobs: **Click** and
  **Others**. The DAW plugins expose them as automatable parameters; the
  browser page has per-player rows.
- **Don't hear anyone?** Everyone must actually be *playing* — silence is
  silence, there's no idle hiss. Check "If something's wrong" below.
- **Stop/start freely.** Your quiet bars are just silence in your track.
  Nobody's jam breaks if you drop out, and you can come back mid-song.

### Why do I hear everyone one bar late? (record mode)

Because that's the trick that makes this work. A bar of "buffer" swallows
any internet delay up to several hundred milliseconds. Musically it feels
like playing with a very precise echo section, and your brain adopts the
shared click within a minute. Players who've done it describe the first
jam as "weird for eight bars, then it just works".

---

## You're hosting

One person runs the **hub** — the shared clock, mixer and recorder. It runs
on any computer, ideally the one with the best (wired) connection.

### Start a session

**Mac (two commands, once each):**

```sh
git clone https://github.com/spidertje/jamjar.git
cd jamjar
tools/macos/jamjar install   # one-time build
tools/macos/jamjar host      # hub in the background + opens the dashboard
```

**Docker** (a NAS, home server, small VPS):

```sh
docker run -d --name jamjar-hub --restart unless-stopped \
  -p 9443:9443 -p 9443:9443/udp -p 9444:9444 -v jamjar-data:/data \
  -e JAMJAR_MODE=both \
  -e JAMJAR_PUBLIC_URL=https://THIS-HOST:9444 \
  -e JAMJAR_WS_URL=wss://THIS-HOST:9443 \
  -e JAMJAR_TOKEN=your-s…here \
  ghcr.io/spidertje/jamjar-hub:latest
```

…then open `https://THIS-HOST:9444`. Playing across the internet (router
port forward, free certificates, VPS): the [internet guide](INTERNET.md)
walks through it; the flow afterwards is identical.

### Invite your band

In the dashboard:

1. Enter your **host key** top-right — it's the same session word the hub
   started with. Once; only your browser remembers it.
2. Click **create invite link**, type the player's name. You get **both
   links** (🎸 jam / 🎙 record), labeled in plain words — send the one the
   band picked. (An invite works once total, whichever link is used.)
3. Get it to them however the band talks: **WhatsApp** opens with the
   message already written, **QR code** for a phone across the room,
   **Share…** on mobile, **email** if the hub has a mail key — and if the
   host enabled **Telegram push**, the link lands in the band's Telegram
   chat the second you mint it.
4. Each link works for **that name only, once**, and expires on its own.
   Lost link? Revoke it, mint a new one.

No one types a password, a port, or an IP. Ever.

### Running the jam

- The dashboard's **live room** shows who's connected (record and live
  players both appear there).
- Someone derailing the song? **Kick** — their client stops immediately
  (their recorded track stays intact up to that point).
- **A shared backing track**: the live-room card takes a WAV upload and
  streams it as the virtual band member `backing` — everyone hears the
  same take at the same bars, you can mix/mute it like any player, and it
  lands in the bundle as a stem. Rehearse *with the record*, not against a
  phone speaker.
- Everyone presses play whenever; the click is the conductor.

### After the jam — your recording is already there

The dashboard lists the session with its length:

- Press ▶ for an instant **mixdown preview**, or
- open **the tape** (`/tape/<session>`): the real stems play back on the
  original grid in your browser; a timeline shows who was in the room take
  by take; mute/solo/**spotlight** anyone while listening; pin
  **take-anchored notes** ("take 12, keep this one") that travel with the
  session as `notes.json`,
- or **Download bundle (.zip)**: one audio track per player (missed bars
  are silence, nothing drifts), the click track, a 16-bit **mixdown** you
  can text anyone, and a **REAPER project** that opens with the whole jam
  laid out at position zero.

Hand it to whoever mixes. That's the whole pipeline.

---

## Choosing what jamjar hears (your input)

- **In REAPER / GarageBand / Logic:** jamjar sends **whatever your track
  receives** — pick it in the track's input menu. Built-in microphone,
  interface mic, guitar straight into an interface, even a software
  instrument on that track. Stereo sources are folded to mono (you jam as
  one stem).
- **Standalone / desktop app:** the **bottom bar** of the window picks
  everything: **in:** lists your system default plus every microphone /
  interface your OS reports, **out:** does the same for playback, and
  **rescan** re-reads the list when you hot-plug an interface. Pick your
  source *before* you press Join — the label reminds you: *device changes
  apply on the next Join*. Same on macOS, Windows and Linux.

  ![the app's device bar: input, output, rescan](img/macos-device-bar.png)

  The terminal client offers the same choice as a **numbered picker** on
  first start (Enter keeps the default), and `--in "Focusrite"` (name
  substring) or `--in 2` works non-interactively
  (`jamjar-client --devices` lists everything).
- **In the browser:** whatever the browser microphone permission points
  at — the OS input setting picks which that is.
- **What lands in your recording** is exactly what the input hears: your
  voice/instrument only — never the click or your bandmates.

Best practice: one mic or instrument per player, gain set on your interface
(or in OS input settings), headphones wired. The built-in mic works in a
pinch, but it can catch a little click bleed from your headphones — an
interface input gives you clean stems and volume control.

---

## In the jam room — your controls

The browser page and the jamjar app both grew a small mixing desk while
you jam. None of it is recorded anywhere — your mix, your chat, your ears.

**Your own mixer.** Every bandmate has a row with their name: slide to
change **their volume in your ears**, and tick the box (the web page) to
**mute just them**. In the app each row carries two small buttons: **m**
mutes that player, **s** solos them — hear one player alone. Nobody
else's mix changes, ever.

![the browser jam room: mixer rows, deck buttons, chat](img/web-room-marco.png)

**Room chat.** A small text box under the mixer — press **C** to jump to
it, Enter to send. Names can't be faked (the hub writes them itself) and
nothing is stored: chat lives only while the jam is up.

**The shared tape deck.** The host can load up to six short WAV clips
(count-ins, click tracks, a reference mix) from the dashboard. **Anyone**
in the room can fire them — buttons, or number keys **1-6** (**0** stops) —
and everyone hears it at the same moment. The button glows while a slot
runs.

**Hear myself.** The *hear myself (8 s)* button plays your own audio back
to you for eight seconds, delayed and processed exactly like your
bandmates hear it — the honest way to check your sound before the take.

**Keys (both clients).** SPACE or the big button: mute your mic (**m** on
the web page) · **1-6** fire deck slots, **0** stops · **C** jump to chat ·
the app adds **Cmd/Ctrl+D** to leave. Hotkeys sleep while you're typing.

**Test my line.** Before you join, the *test my line* button measures the
round trip to the hub and tells you honestly whether live fold or record
mode will feel better from where you sit.

**It comes back.** Close the tab by accident, or lose wifi mid-take: the
browser rejoins the invite by itself; the app retries with growing pauses
(press Leave to stop it, and *last jams* fills the join bar next time you
open it). On the app the noise-gate ladder sits in the bottom bar too —
one knob that keeps room bleed and talkback out of everyone's ears.

**Phone?** On https hubs the jam page installs like an app (browser menu →
*Add to Home screen*) and opens with your last invite ready.

![the same room from the other side](img/web-room-polo.png)

---

## If something's wrong

| What you see/hear | What to do |
|---|---|
| Link says "unable to connect" | The hub isn't reachable at that address — the host needs to fix its URL setup ([internet guide](INTERNET.md) covers the two-port case for Docker). |
| No click, no others in the DAW | You're not connected: click your join link **again**, then restart the DAW (it reads the join settings at startup). |
| Click, but no bandmates | Nobody else is transmitting (silent = nothing to hear), or they joined after you started listening — press stop/play. Still nothing? Ask the host if you appear in the dashboard. |
| Mic never allowed / stays silent | Browsers only hand out the microphone on an https (or localhost) page, and only after you press Join. Re-open the invite, allow the prompt. |
| Everyone sounds like a robot / dropouts | Usually Bluetooth (never) or Wi-Fi congestion. Cable up, retry. Each player needs roughly 100 kbit/s up and down in record mode. |
| 🎸 mode: choppy fold | One person's pipe is bad — the buffer readouts name who. Grow the buffer (or fall back to 🎙 record mode for tonight; it tolerates almost anything). |
| Invite says already used / expired | It's one-use by design — the host mints a fresh one in seconds. |
| "Name taken" | Someone joined with your name; the host can kick them or you pick another name. |
| Plugin not in the GarageBand/REAPER list | The host runs the install once (it self-checks with Apple's `auval` / REAPER's scan). Then restart the host app. |
| It cuts out when your laptop sleeps | Wake it; jamjar reconnects on its own. Long jams: disable sleep. macOS ships the GUI as an .app bundle for the same reason (App Nap). |
| Host's machine needs a health check | `tools/macos/jamjar status` (Mac) prints exactly who's loaded, connected, sending, hearing. |

**The golden rule when debugging: headphones wired, Bluetooth off, host
dashboard open.** Nine of ten problems are Bluetooth.

## Quick FAQ

**Do I need an account? Any cloud?** No. Sessions live on the host's
computer. Nothing leaves except your audio, to your bandmates.

**Is everything recorded?** Only in 🎙 record mode — all players' tracks,
on the host machine — which is also why you only join jams you're meant to
be in. 🎸 live mode writes nothing, ever; the hub can't even open the
audio (it's end-to-end sealed).

**How much internet?** Roughly 100 kbit/s each way per player (record
mode; the host can dial the codec rate down for bad uplinks). A phone
hotspot works in a pinch (wired headphones!).

**Different DAWs in the same jam?** Absolutely. REAPER on one side,
GarageBand on the other, someone on the phone browser — the hub doesn't
care, and the stems still line up.

**Tempo?** The session has one tempo, set when the host starts it (default
120). Keep your project's tempo the same and everything is perfect.

**Can I use my mic AND jamjar?** jamjar sends what's on your track —
mic into your DAW works like any input; just don't let the click bleed into
it (headphones, again).

**Can we switch modes mid-jam?** No — pick together before you start. (A
`both` hub runs both rooms side by side, so the band can also split — just
know the rooms are separate: fold players aren't in the recording, and the
two groups don't hear each other.)
