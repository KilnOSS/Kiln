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
notary_profile="${KILN_NOTARY_PROFILE:-}"

# A notarized release needs the app stapled before it goes into the ZIP and
# DMG, so the ticket travels with both artifacts. build.sh does that step.
if [ -n "$notary_profile" ]; then
  if ! codesign -dv --verbose=2 "$app" 2>&1 | grep -q "^Authority=Developer ID Application"; then
    echo "KILN_NOTARY_PROFILE is set but $app is not Developer ID signed; run KILN_NOTARY_PROFILE=$notary_profile ./build.sh first." >&2
    exit 1
  fi
  if ! xcrun stapler validate "$app" >/dev/null 2>&1; then
    echo "$app has no stapled notarization ticket; run KILN_NOTARY_PROFILE=$notary_profile ./build.sh first." >&2
    exit 1
  fi
fi

ditto -c -k --keepParent "$app" "$zip"
(cd "$out" && shasum -a 256 "Kiln-$version.zip" > "Kiln-$version.zip.sha256")

bg_png="$out/dmg-bg.png"
swift -module-cache-path "${TMPDIR:-/tmp}/swift-module-cache" \
  scripts/make-dmg-bg.swift "$bg_png" "$version"

rm -f "$dmg" "$rw_dmg"
if command -v create-dmg >/dev/null 2>&1; then
  staging="$out/dmg-root"
  rm -rf "$staging"
  mkdir -p "$staging"
  cp -R "$app" "$staging/"
  create-dmg \
    --volname "$volname" \
    --background "$bg_png" \
    --window-pos 200 140 \
    --window-size 660 428 \
    --icon-size 112 \
    --text-size 13 \
    --icon "Kiln.app" 175 195 \
    --hide-extension "Kiln.app" \
    --app-drop-link 485 195 \
    --no-internet-enable \
    "$dmg" \
    "$staging"
  rm -rf "$staging" "$bg_png"
else
  staging="$out/dmg-root"
  rm -rf "$staging"
  mkdir -p "$staging/.background"
  cp -R "$app" "$staging/"
  ln -s /Applications "$staging/Applications"
  cp "$bg_png" "$staging/.background/background.png"
  rm -f "$bg_png"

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

  if [[ -d "$mount_dir" ]]; then
    hdiutil detach -quiet "$mount_dir" || hdiutil detach -force -quiet "$mount_dir" || true
  fi

  hdiutil attach -quiet -readwrite -noverify -noautoopen "$rw_dmg"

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

  SetFile -a V "$mount_dir/.background" 2>/dev/null || true
  sync
  hdiutil detach -quiet "$mount_dir"

  hdiutil convert -quiet "$rw_dmg" -format UDZO -imagekey zlib-level=9 -ov -o "$dmg"
  rm -f "$rw_dmg"
  trap - EXIT
fi

# Sign the DMG with the same Developer ID preference as build.sh (ad hoc
# otherwise). Only a Developer ID signature can be notarized or timestamped.
identities="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/^ *[0-9]*) [0-9A-F]* "\(.*\)"/\1/p')"
identity="${KILN_SIGN_IDENTITY:-$(printf '%s\n' "$identities" | sed -n '/^Developer ID Application:/p' | head -1)}"
[ -n "$identity" ] || identity="$(printf '%s\n' "$identities" | head -1)"
sign_id="${identity:--}"
case "$sign_id" in
  "Developer ID"*) timestamp=(--timestamp) ;;
  *) timestamp=(--timestamp=none) ;;
esac
echo "Signing DMG as: $sign_id (${timestamp[0]})"
codesign --force "${timestamp[@]}" --sign "$sign_id" "$dmg"
codesign --verify "$dmg"

# Notarize and staple the DMG before checksums are written, because stapling
# changes the file. The DMG holds the already-stapled app.
if [ -n "$notary_profile" ]; then
  scripts/notarize.sh "$dmg"
fi

(cd "$out" && shasum -a 256 "Kiln-$version.dmg" > "Kiln-$version.dmg.sha256")

echo "Packaged Kiln $version:"
echo "  $zip"
echo "  $dmg"
