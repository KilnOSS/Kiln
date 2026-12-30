#!/bin/bash
# Notarize and staple a signed artifact (.app or .dmg) with notarytool.
#
# Credentials are never passed on the command line or committed. Store them
# once in the keychain, then point KILN_NOTARY_PROFILE at that profile:
#   xcrun notarytool store-credentials "kiln-notary" \
#     --apple-id "you@example.com" --team-id TEAMID --password "app-specific-password"
#   KILN_NOTARY_PROFILE=kiln-notary ./scripts/notarize.sh .build/Kiln.app
#
# Only a Developer ID-signed artifact can be notarized. A .app is submitted
# inside a temporary ZIP and the .app itself is stapled; a .dmg is submitted
# and stapled directly. Re-signing after stapling invalidates the ticket, so
# run this last.
set -euo pipefail
cd "$(dirname "$0")/.."

artifact="${1:-.build/Kiln.app}"
profile="${KILN_NOTARY_PROFILE:-}"

[ -n "$profile" ] || {
  echo "Set KILN_NOTARY_PROFILE to a notarytool keychain profile." >&2
  exit 1
}
[ -e "$artifact" ] || { echo "Missing artifact: $artifact" >&2; exit 1; }
command -v xcrun >/dev/null || { echo "xcrun is required (Xcode or Command Line Tools)." >&2; exit 1; }

# The notary service rejects development and ad hoc signatures.
case "$artifact" in
  *.app|*.dmg)
    if ! codesign -dv --verbose=2 "$artifact" 2>&1 | grep -q "^Authority=Developer ID Application"; then
      echo "Notarization requires a Developer ID Application signature: $artifact" >&2
      exit 1
    fi
    ;;
esac

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT

submit="$artifact"
case "$artifact" in
  *.app)
    submit="$tmp_dir/$(basename "${artifact%.app}").zip"
    ditto -c -k --keepParent "$artifact" "$submit"
    ;;
  *.dmg)
    hdiutil verify "$artifact" >/dev/null
    ;;
  *.zip)
    # A ZIP can be notarized but not stapled; staple the app inside it instead.
    ;;
  *)
    echo "Unsupported artifact (expected .app, .dmg or .zip): $artifact" >&2
    exit 1
    ;;
esac

echo "Submitting $(basename "$artifact") with profile $profile (this can take a few minutes)"
xcrun notarytool submit "$submit" --keychain-profile "$profile" --wait

case "$artifact" in
  *.app|*.dmg)
    xcrun stapler staple "$artifact"
    xcrun stapler validate "$artifact"
    ;;
esac

echo "Notarization complete: $artifact"
