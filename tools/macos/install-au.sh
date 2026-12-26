#!/usr/bin/env bash
# Install JamJar.component into the per-user Audio Units folder and verify
# it with auval. No sudo needed. Pass a path to a .component if not sitting
# next to the repo build (e.g. an unzipped download).
set -euo pipefail
cd "$(dirname "$0")/../.."
SRC=${1:-dist/JamJar.component}
[[ -d $SRC ]] || { echo "not found: $SRC" >&2; exit 1; }

DEST="$HOME/Library/Audio/Plug-Ins/Components/JamJar.component"
rm -rf "$DEST"
mkdir -p "$(dirname "$DEST")"
cp -R "$SRC" "$DEST"
# downloaded zips carry the quarantine flag; hosts refuse to load them
xattr -dr com.apple.quarantine "$DEST" 2>/dev/null || true

PLIST="$DEST/Contents/Info.plist"
SUB=$(plutil -extract AudioComponents.0.subtype raw "$PLIST")
MAN=$(plutil -extract AudioComponents.0.manufacturer raw "$PLIST")

# macOS caches the Audio Component database; without this the freshly
# installed unit stays invisible to hosts (auval: "didn't find the
# component") until the next login. Verified necessary on macOS 15.7.
LSREG=/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister
[[ -x $LSREG ]] && "$LSREG" -f "$DEST"
sleep 2

echo "installed: $DEST"
echo "validating (auval -v aufx $SUB $MAN) ..."
if auval -v aufx "$SUB" "$MAN"; then
    echo
    echo "jamjar AU is installed and passes auval."
    echo "Start GarageBand, add jamjar on an audio track (Effects), then"
    echo "click your jamjar:// join link so ~/.jamjar/config.env exists"
    echo "*before* GarageBand starts."
else
    echo "auval reported problems — see output above" >&2
    exit 1
fi
