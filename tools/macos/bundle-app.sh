#!/bin/bash
# Build a minimal .app bundle for jamjar-desktop (macOS).
# NSAppSleepDisabled matters: macOS App Nap throttles backgrounded apps'
# timers and socket wakeups — an audio jam client must never nap.
#   usage: tools/macos/bundle-app.sh [output-dir]
set -eu
OUT=${1:-$HOME/jamjar-app}
BIN=${JJ_BIN:-$(dirname "$0")/../../crates/desktop/target/release/jamjar-desktop}
APP="$OUT/jamjar-desktop.app"
mkdir -p "$APP/Contents/MacOS"
cp "$BIN" "$APP/Contents/MacOS/jamjar-desktop"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>jamjar-desktop</string>
  <key>CFBundleIdentifier</key><string>com.spidertje.jamjar.desktop</string>
  <key>CFBundleName</key><string>jamjar-desktop</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.3.4</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSAppSleepDisabled</key><true/>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
codesign -s - -f "$APP" 2>/dev/null || true
cat > "$OUT/HOWTO.txt" <<'TXT'
jamjar - internet jam room (aligned interval loop jamming)

first run (nobody paid Apple for a signature, so macOS warns once -
this one-time approval, then double-clicking just works):
  double-click the app, accept the warning, then open
  System Settings -> Privacy & Security and press "Open Anyway"
  at the bottom (macOS 14 and older: right-click -> Open instead)
or from a terminal once:
  xattr -dr com.apple.quarantine jamjar-desktop.app

window app (double-click it, or use the invite link):
  open jamjar-desktop.app --args --url wss://HOST:9443 --token SESSIONKEY --name yourname

your mic: the app bottom bar lists every input device (+ system
default), "out:" picks playback, "rescan" after hot-plugging;
device changes apply on the next Join. The same bar holds the
noise gate - it keeps room bleed out of everyone's ears.

in the jam room: every bandmate has a mixer row (their volume in
YOUR ears; m mutes one, s solos one - nobody else's mix changes);
a chat box (C jumps there, Enter sends); deck buttons plus number
keys 1-6 fire the host's count-ins and clicks (0 stops);
"hear myself (8 s)" plays you exactly what the room hears;
Cmd+D leaves, SPACE mutes your mic. If the wifi hiccups the app
rejoins by itself, and last jams refill the join bar next time.

Easiest: open the invite link your host sent - it fills all of
this in. Headphones are a hard requirement; mic needs https/wss.
TXT
echo "bundled: $APP (HOWTO.txt beside it)"
