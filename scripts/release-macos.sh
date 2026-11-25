#!/usr/bin/env bash
# Build a signed, notarized Apple Silicon Effortline app and disk image for testers.
#
# One-time setup is in docs/engineering/delivery.md ("macOS release build"). This script needs:
#   APPLE_SIGNING_IDENTITY   "Developer ID Application: <name> (<team id>)" from your keychain
# and notarization credentials, either an App Store Connect API key:
#   APPLE_API_ISSUER, APPLE_API_KEY, APPLE_API_KEY_PATH
# or an Apple ID with an app-specific password:
#   APPLE_ID, APPLE_PASSWORD, APPLE_TEAM_ID
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
target="aarch64-apple-darwin"

fail() {
  echo "release-macos: $1" >&2
  exit 1
}

[[ "$(uname -s)" == "Darwin" ]] || fail "run this on macOS."
[[ -n "${APPLE_SIGNING_IDENTITY:-}" ]] || fail "set APPLE_SIGNING_IDENTITY to your Developer ID Application identity."
[[ "$APPLE_SIGNING_IDENTITY" == "Developer ID Application:"* ]] ||
  fail "APPLE_SIGNING_IDENTITY must be a Developer ID Application identity, not \"$APPLE_SIGNING_IDENTITY\"."
security find-identity -v -p codesigning | grep -Fq "$APPLE_SIGNING_IDENTITY" ||
  fail "the identity \"$APPLE_SIGNING_IDENTITY\" is not in your keychain."
if [[ -n "${APPLE_API_KEY:-}" ]]; then
  [[ -n "${APPLE_API_ISSUER:-}" && -f "${APPLE_API_KEY_PATH:-}" ]] ||
    fail "with APPLE_API_KEY, also set APPLE_API_ISSUER and APPLE_API_KEY_PATH to the .p8 file."
elif [[ -n "${APPLE_ID:-}" ]]; then
  [[ -n "${APPLE_PASSWORD:-}" && -n "${APPLE_TEAM_ID:-}" ]] ||
    fail "with APPLE_ID, also set APPLE_PASSWORD (an app-specific password) and APPLE_TEAM_ID."
else
  fail "set notarization credentials: APPLE_API_KEY, APPLE_API_ISSUER, and APPLE_API_KEY_PATH, or APPLE_ID, APPLE_PASSWORD, and APPLE_TEAM_ID."
fi

cd "$repo"
pnpm --dir apps/desktop install --frozen-lockfile
# The app lists the licenses of exactly what this build ships (D4).
pnpm --dir apps/desktop licenses
# Tauri signs with the hardened runtime, notarizes, and staples when the variables above are set.
pnpm --dir apps/desktop tauri build --target "$target" --bundles app,dmg

bundle="$repo/target/$target/release/bundle"
app="$bundle/macos/Effortline.app"
dmg="$(find "$bundle/dmg" -maxdepth 1 -name '*.dmg' | head -1)"
[[ -d "$app" && -f "$dmg" ]] || fail "the build did not produce an app and a disk image under $bundle."

codesign --verify --deep --strict --verbose=2 "$app"
xcrun stapler validate "$app"
spctl --assess --type execute --verbose=2 "$app"
# Tauri notarizes the app; notarize and staple the disk image too, so it opens cleanly on download.
if [[ -n "${APPLE_API_KEY:-}" ]]; then
  xcrun notarytool submit "$dmg" --wait \
    --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER"
else
  xcrun notarytool submit "$dmg" --wait \
    --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID"
fi
xcrun stapler staple "$dmg"
spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"

echo "Signed and notarized: $dmg"
