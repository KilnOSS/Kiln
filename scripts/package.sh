#!/bin/bash
# Package the signed app as a zip and a DMG. Run ./build.sh first.
set -euo pipefail
cd "$(dirname "$0")/.."
app=".build/Kiln.app"
out=".build"
[[ -d "$app" ]] || { echo "Build the app first: ./build.sh" >&2; exit 1; }
version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' app/Info.plist)"
zip="$out/Kiln-$version.zip"
dmg="$out/Kiln-$version.dmg"

ditto -c -k --keepParent "$app" "$zip"
shasum -a 256 "$zip" > "$zip.sha256"

staging="$out/dmg-root"
rm -rf "$staging"
mkdir -p "$staging"
cp -R "$app" "$staging/"
ln -s /Applications "$staging/Applications"
hdiutil create -quiet -volname "Kiln $version" -srcfolder "$staging" -ov -format UDZO "$dmg"
rm -rf "$staging"

# Sign the DMG too, with the user's identity when one exists (ad hoc otherwise).
identity="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/^ *[0-9]*) [0-9A-F]* "\(.*\)"/\1/p' | head -1)"
sign_id="${identity:--}"
echo "Signing DMG as: $sign_id"
codesign --force --sign "$sign_id" "$dmg"
codesign --verify "$dmg"

shasum -a 256 "$dmg" > "$dmg.sha256"

echo "Packaged Kiln $version:"
echo "  $zip"
echo "  $dmg"
