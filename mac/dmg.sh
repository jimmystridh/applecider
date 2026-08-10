#!/bin/zsh
# Build a distributable disk image from the assembled .app.
# Usage: ./dmg.sh    (runs bundle.sh first)
#
# For distribution beyond this machine you additionally need:
#   1. A Developer ID Application certificate:
#        codesign --force --deep --options runtime \
#          --sign "Developer ID Application: <name>" build/AppleCider.app
#   2. Notarization:
#        xcrun notarytool submit build/AppleCider.dmg \
#          --keychain-profile <profile> --wait
#        xcrun stapler staple build/AppleCider.dmg
#   3. (Optional) Sparkle for in-app updates: add the SPM package, generate
#      EdDSA keys with Sparkle's generate_keys, host an appcast, and set
#      SUFeedURL + SUPublicEDKey in Info.plist.
set -euo pipefail
cd "$(dirname "$0")"

./bundle.sh release

echo "==> creating build/AppleCider.dmg"
rm -f build/AppleCider.dmg
STAGING=$(mktemp -d)
cp -R build/AppleCider.app "$STAGING/"
ln -s /Applications "$STAGING/Applications"
hdiutil create -volname "Apple Cider" -srcfolder "$STAGING" -ov -format UDZO \
    build/AppleCider.dmg
rm -rf "$STAGING"
echo "==> done: $(pwd)/build/AppleCider.dmg"
