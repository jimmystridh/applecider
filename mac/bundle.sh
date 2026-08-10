#!/bin/zsh
# Assemble AppleCider.app from the SPM build + the Rust agent.
# Usage: ./bundle.sh [debug|release]   (default: release)
set -euo pipefail
cd "$(dirname "$0")"

CONFIG="${1:-release}"
APP="build/AppleCider.app"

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

echo "==> codesigning (ad-hoc)"
codesign --force --sign - "$APP/Contents/MacOS/ciderd"
codesign --force --sign - "$APP"

echo "==> done: $(pwd)/$APP"
