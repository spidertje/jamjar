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
  <key>CFBundleShortVersionString</key><string>0.3.0</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSAppSleepDisabled</key><true/>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
codesign -s - -f "$APP" 2>/dev/null || true
echo "bundled: $APP"
