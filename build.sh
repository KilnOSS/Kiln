#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
app="$PWD/.build/Kiln.app"
bin="$app/Contents/MacOS"
plist="app/Info.plist"
version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$plist")"
build="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$plist")"
target="$(uname -m)-apple-macos14.0"
engine_bin="engine/target/release/kiln-engine"
mkdir -p "$bin"
cp "$plist" "$app/Contents/"
if [ -f "$engine_bin" ]; then
  echo "Engine before: $(stat -f%z "$engine_bin") bytes (target $target, -j 2)"
else
  echo "Engine before: not built (target $target, -j 2)"
fi
(cd engine && cargo build --locked --release -j 2)
echo "Engine after:  $(stat -f%z "$engine_bin") bytes (target $target)"
cp "$engine_bin" "$bin/kiln-engine"
swiftc -O -parse-as-library -target "$target" app/Sources/*.swift app/Sources/Models/*.swift app/Sources/Views/*.swift -o "$bin/Kiln"
# Prefer the user's real signing identity; fall back to ad hoc on CI or a fresh Mac.
identity="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/^ *[0-9]*) [0-9A-F]* "\(.*\)"/\1/p' | head -1)"
sign_id="${identity:--}"
echo "Signing as: $sign_id"
codesign --force --options runtime --timestamp=none --sign "$sign_id" "$bin/kiln-engine"
codesign --force --options runtime --timestamp=none --sign "$sign_id" "$app"
codesign --verify --deep --strict "$app"
echo "Signed by: $(codesign -dv --verbose=2 "$app" 2>&1 | sed -n 's/^Authority=//p' | head -1)"
echo "Kiln $version ($build) built at $app"
