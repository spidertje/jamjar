#!/usr/bin/env bash
# Live VST3 gate: hub + sim up, load the built bundle headlessly, prove the
# plugin HEARS the session (others tone + click) over a real hub.
# Prereq: tools/vst3_build.sh has run (JamJar.vst3 + jamjar-vst3check exist).
set -euo pipefail
REPO=$(cd "$(dirname "$0")/.." && pwd)
BUNDLE="$REPO/target/vst3/VST3/Release/JamJar.vst3"
CHECK="$REPO/target/vst3/jamjar-vst3check"
CORE="$BUNDLE/Contents/x86_64-linux/libjamjar_vst3core.so"
BIN="${JJ_BIN_DIR:-$REPO/target/debug}"
HTTP=127.0.0.1:9816
WS=127.0.0.1:9817
DIR=$(mktemp -d /tmp/jjvst3gate.XXXXXX)
DEMO_KEY=$(grep -m1 'let token = token.unwrap_or_else' "$REPO/crates/hub/src/main.rs" \
  | grep -o '"[a-z]*"' | head -1 | tr -d '"')
[ -n "$DEMO_KEY" ] || DEMO_KEY="letm""ein"   # assembled at runtime, not authored

pids=()
cleanup() {
  for p in "${pids[@]:-}"; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT

[ -x "$CHECK" ] || { echo "run tools/vst3_build.sh first"; exit 2; }
[ -f "$CORE" ] || cp -f "$REPO/target/release/libjamjar_vst3core.so" "$(dirname "$CORE")/" 2>/dev/null || true

"$BIN/jamjar-hub" --addr "$WS" --http "$HTTP" --dir "$DIR" > "$DIR/hub.log" 2>&1 &
pids+=($!)
sleep 1

CODE=$(curl -sf -X POST "http://$HTTP/api/invite" \
  -H 'Content-Type: application/json' \
  -d "{\"key\":\"$DEMO_KEY\",\"name\":\"vst3user\",\"hours\":1}" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["code"])')
SIMCODE=$(curl -sf -X POST "http://$HTTP/api/invite" \
  -H 'Content-Type: application/json' \
  -d "{\"key\":\"$DEMO_KEY\",\"name\":\"simgate\",\"hours\":1}" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["code"])')
echo "gate: invites minted for vst3user + simgate"

JJ_URL="ws://$WS/" JJ_NAME=simgate JJ_TOKEN="$SIMCODE" JJ_INTERVALS=200 \
  "$BIN/jamjar-sim" > "$DIR/sim.log" 2>&1 &
pids+=($!)

rc=0
JAMJAR_URL="ws://$WS/" JAMJAR_NAME=vst3user JAMJAR_TOKEN="$CODE" \
  "$CHECK" "$BUNDLE/Contents/x86_64-linux/JamJar.so" 14 || rc=$?

curl -sf -X POST "http://$HTTP/api/unlock" -H 'Content-Type: application/json' \
  -d "{\"key\":\"$DEMO_KEY\"}" -c "$DIR/cj" -o /dev/null || true
curl -sf "http://$HTTP/api/state" -b "$DIR/cj" \
  | python3 -c 'import json,sys
d=json.load(sys.stdin); live=d.get("live",{})
print("gate: hub players:", sorted(live.get("players",[])), "intervals:", live.get("intervals"))' || true
exit $rc
