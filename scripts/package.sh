#!/bin/bash
# Package the signed app as a zip and a styled DMG. Run ./build.sh first.
set -euo pipefail
cd "$(dirname "$0")/.."
app=".build/Kiln.app"
out=".build"
[[ -d "$app" ]] || { echo "Build the app first: ./build.sh" >&2; exit 1; }
version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' app/Info.plist)"
volname="Kiln $version"
zip="$out/Kiln-$version.zip"
dmg="$out/Kiln-$version.dmg"
rw_dmg="$out/Kiln-$version-rw.dmg"

ditto -c -k --keepParent "$app" "$zip"
shasum -a 256 "$zip" > "$zip.sha256"

staging="$out/dmg-root"
rm -rf "$staging" "$rw_dmg"
mkdir -p "$staging/.background"
cp -R "$app" "$staging/"
ln -s /Applications "$staging/Applications"

# Generate Retina installer background (660x400 logical, 1320x800 pixels).
swift -module-cache-path "${TMPDIR:-/tmp}/swift-module-cache" \
  scripts/make-dmg-bg.swift "$staging/.background/background.png" "$version"

# Build a writable DMG first so we can style its Finder window layout.
hdiutil create -quiet -volname "$volname" -srcfolder "$staging" -ov -format UDRW -fs HFS+ "$rw_dmg"
rm -rf "$staging"

mount_dir="/Volumes/$volname"
cleanup() {
  if [[ -d "$mount_dir" ]]; then
    hdiutil detach -quiet "$mount_dir" || hdiutil detach -force -quiet "$mount_dir" || true
  fi
  rm -f "$rw_dmg"
}
trap cleanup EXIT

# Detach any stale mount with the same volume name first.
if [[ -d "$mount_dir" ]]; then
  hdiutil detach -quiet "$mount_dir" || hdiutil detach -force -quiet "$mount_dir" || true
fi

hdiutil attach -quiet -readwrite -noverify -noautoopen "$rw_dmg"

# Style the DMG window in Finder (best-effort; skips cleanly on headless CI if Finder isn't available).
if osascript <<EOF
tell application "Finder"
  tell disk "$volname"
    open
    set current view of container window to icon view
    set toolbar visible of container window to false
    set statusbar visible of container window to false
    set the bounds of container window to {200, 140, 860, 568}
    set viewOptions to the icon view options of container window
    set arrangement of viewOptions to not arranged
    set icon size of viewOptions to 112
    set text size of viewOptions to 13
    set background picture of viewOptions to (POSIX file "$mount_dir/.background/background.png" as alias)
    set position of item "Kiln.app" of container window to {175, 195}
    set position of item "Applications" of container window to {485, 195}
    update without registering applications
    close
    open
    delay 2
    close
  end tell
end tell
EOF
then
  echo "Styled DMG Finder layout."
else
  echo "Warning: Could not style DMG Finder layout via osascript; continuing." >&2
fi

# Hide the .background folder and flush pending writes before detaching.
SetFile -a V "$mount_dir/.background" 2>/dev/null || true
sync
hdiutil detach -quiet "$mount_dir"

# Convert to compressed read-only DMG.
hdiutil convert -quiet "$rw_dmg" -format UDZO -imagekey zlib-level=9 -ov -o "$dmg"
rm -f "$rw_dmg"
trap - EXIT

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
