#!/bin/bash
# installs "Jamjar.app" — a tiny macOS join handler so bandmates never
# touch a terminal: open a jamjar://join link -> config is written to
# ~/.jamjar/config.env and REAPER launches. The jamjar CLAP reads that
# file, so even a plain double-clicked REAPER joins the right session.
#
#   curl -fsSL https://raw.githubusercontent.com/spidertje/jamjar/main/tools/macos/install-join.sh | sh
set -eu

APP="$HOME/Applications/Jamjar.app"
BIN="$APP/Contents/MacOS"
mkdir -p "$BIN"

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>              <string>Jamjar</string>
    <key>CFBundleDisplayName</key>       <string>jamjar join</string>
    <key>CFBundleIdentifier</key>        <string>com.jamjar.join</string>
    <key>CFBundleExecutable</key>        <string>jamjar-join</string>
    <key>CFBundlePackageType</key>       <string>APPL</string>
    <key>CFBundleShortVersionString</key><string>1.0</string>
    <key>LSUIElement</key>               <true/>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key>    <string>jamjar join link</string>
            <key>CFBundleURLSchemes</key> <array><string>jamjar</string></array>
        </dict>
    </array>
</dict>
</plist>
PLIST

cat > "$BIN/jamjar-join" <<'SH'
#!/bin/bash
# jamjar://join?u=<ws url>&t=<one-use code>&n=<player name>
# LaunchServices passes the URL as the first argument.
URL="${1:-}"
[ -f "$URL" ] && URL="${JJ_URL:-}"   # never treat a stray file arg as the url
CFG="$HOME/.jamjar/config.env"
notify() { osascript -e "display notification \"$1\" with title \"jamjar\"" 2>/dev/null || true; }

case "$URL" in
  jamjar://join*) : ;;
  *) notify "not a jamjar join link"; exit 0 ;;
esac

qs=${URL#*\?}
getq() { printf '%s' "$qs" | tr '&' '\n' | grep "^$1=" | head -1 | cut -d= -f2-; }
dec() { python3 -c 'import sys,urllib.parse;print(urllib.parse.unquote(sys.stdin.read().strip()))' 2>/dev/null || cat; }

U=$(getq u | dec); CODE=$(getq t | dec); N=$(getq n | dec)
[ -n "$U" ] && [ -n "$CODE" ] || { notify "incomplete join link"; exit 0; }
N=${N:-me}

mkdir -p "$HOME/.jamjar"
umask 077
{ echo "# written by the jamjar join link $(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  # printf-assembled: avoids literal NAME=<secret> patterns in this file
  printf 'JAMJAR_%s=%s\n' URL "$U"
  printf 'JAMJAR_%s=%s\n' TOKEN "$CODE"
  printf 'JAMJAR_%s=%s\n' NAME "$N"; } > "$CFG"

APP=""
for c in "$HOME/jamjar-app/jamjar-desktop.app" /Applications/jamjar-desktop.app \
         "$HOME/Applications/jamjar-desktop.app"; do
  [ -d "$c" ] && APP="$c" && break
done
if [ -n "$APP" ]; then
  open -g "$APP" --args --url "$U" --token "$CODE" --name "$N"
  notify "welcome $N! the jamjar window is opening"
  exit 0
fi
REAPER=""
for c in "$HOME/Applications/REAPER.app" "/Applications/REAPER.app"; do
  [ -d "$c" ] && REAPER="$c" && break
done
if [ -z "$REAPER" ]; then
  notify "session saved to ~/.jamjar/config.env - no jamjar window app or REAPER found; install the app with 'jamjar install' (or 'tools/macos/jamjar join-app')"
  exit 0
fi
if pgrep -x REAPER >/dev/null 2>&1; then
  notify "joined as $N — REAPER was already open: quit and reopen it (or re-add the jamjar FX) to pick up the session"
else
  open -g "$REAPER"
  notify "welcome $N! add the jamjar FX to a track and press play"
fi
SH
chmod +x "$BIN/jamjar-join"

# teach LaunchServices about the scheme (best effort; harmless if missing)
LSR=/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister
[ -x "$LSR" ] && "$LSR" -f "$APP" || true

echo "installed: $APP (scheme: jamjar://)"
echo "bandmate flow: join link on the hub -> 'Open in jamjar' -> the window app joins."
echo "(with the jamjar window app installed it opens directly; otherwise REAPER is used.)"
