#!/bin/zsh
# Assemble AppleCider.app from the SPM build + the Rust agent.
# Usage: ./bundle.sh [debug|release]   (default: release)
set -euo pipefail
cd "$(dirname "$0")"

CONFIG="${1:-release}"
APP="build/AppleCider.app"

# A stable identity keeps the agent's code identity constant across rebuilds,
# so its launchd registration and privacy grants (App Management) keep
# matching. An ad-hoc signature ("-") changes with every build.
IDENTITY="${CODESIGN_IDENTITY:-Apple Development: Jimmy Strid (JPVVMXVTW4)}"
if [[ "$IDENTITY" != "-" ]] && ! security find-identity -v -p codesigning | grep -qF "\"$IDENTITY\""; then
    echo "warning: signing identity '$IDENTITY' not found; signing ad-hoc" >&2
    echo "         (launchd registration and privacy grants reset on every rebuild)" >&2
    IDENTITY="-"
fi

echo "==> swift build -c $CONFIG"
swift build -c "$CONFIG"

echo "==> cargo build --release (agent + CLI stay in lockstep)"
(cd .. && cargo build --release --workspace)

echo "==> assembling $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Library/LaunchAgents"
cp ".build/$CONFIG/AppleCider" "$APP/Contents/MacOS/AppleCider"
cp "../target/release/ciderd" "$APP/Contents/MacOS/ciderd"
cp Info.plist "$APP/Contents/Info.plist"
cp agent.plist "$APP/Contents/Library/LaunchAgents/se.stridh.applecider.agent.plist"
[ -f AppleCider.icns ] && cp AppleCider.icns "$APP/Contents/Resources/AppleCider.icns"

echo "==> codesigning ($IDENTITY)"
codesign --force --timestamp=none --sign "$IDENTITY" \
    --identifier se.stridh.applecider.agent "$APP/Contents/MacOS/ciderd"
codesign --force --timestamp=none --sign "$IDENTITY" "$APP"

echo "==> done: $(pwd)/$APP"
