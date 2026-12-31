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
resources="$app/Contents/Resources"
mkdir -p "$resources"
xcrun actool app/Kiln.icon --compile "$resources" --app-icon Kiln \
  --platform macosx --minimum-deployment-target 14.0 \
  --output-partial-info-plist .build/icon.plist --output-format human-readable-text
/usr/libexec/PlistBuddy -c "Merge .build/icon.plist" "$app/Contents/Info.plist"
if [ -f "$engine_bin" ]; then
  echo "Engine before: $(stat -f%z "$engine_bin") bytes (target $target, -j 2)"
else
  echo "Engine before: not built (target $target, -j 2)"
fi
# `panic = abort` never unwinds, so the unwind tables are dead weight that
# every spawned engine process would page in. Keep any caller-supplied flags.
export RUSTFLAGS="${RUSTFLAGS:-} -C force-unwind-tables=no"
(cd engine && cargo build --locked --release -j 2)
echo "Engine after:  $(stat -f%z "$engine_bin") bytes (target $target)"
cp "$engine_bin" "$bin/kiln-engine"
swiftc -O -parse-as-library -target "$target" app/Sources/*.swift app/Sources/Workspace/*.swift app/Sources/Inventory/*.swift app/Sources/Models/*.swift app/Sources/Models/Command/*.swift app/Sources/Views/*.swift -o "$bin/Kiln"
# Prefer a Developer ID identity (needed for notarization), then any real
# identity, and fall back to ad hoc on CI or a fresh Mac.
identities="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/^ *[0-9]*) [0-9A-F]* "\(.*\)"/\1/p')"
identity="${KILN_SIGN_IDENTITY:-$(printf '%s\n' "$identities" | sed -n '/^Developer ID Application:/p' | head -1)}"
[ -n "$identity" ] || identity="$(printf '%s\n' "$identities" | head -1)"
sign_id="${identity:--}"

# A secure timestamp is required for notarization and only a Developer ID
# certificate can get one; local development and ad hoc signatures skip it.
case "$sign_id" in
  "Developer ID"*) timestamp=(--timestamp) ;;
  *) timestamp=(--timestamp=none) ;;
esac
echo "Signing as: $sign_id (${timestamp[0]})"
codesign --force --options runtime "${timestamp[@]}" --sign "$sign_id" "$bin/kiln-engine"
codesign --force --options runtime "${timestamp[@]}" --sign "$sign_id" "$app"
codesign --verify --deep --strict "$app"
echo "Signed by: $(codesign -dv --verbose=2 "$app" 2>&1 | sed -n 's/^Authority=//p' | head -1)"

# Optional notarization: only when a notarytool keychain profile is supplied.
if [ -n "${KILN_NOTARY_PROFILE:-}" ]; then
  case "$sign_id" in
    "Developer ID"*) scripts/notarize.sh "$app" ;;
    *)
      echo "KILN_NOTARY_PROFILE is set but '$sign_id' is not a Developer ID identity; not notarizing." >&2
      exit 1
      ;;
  esac
fi

echo "Kiln $version ($build) built at $app"
