#!/usr/bin/env bash
# Cargo runner on macOS (see .cargo/config.toml). Each development build of the desktop app
# gets a new ad-hoc signature, so macOS asks for Keychain access again after every rebuild.
# Signing it with an Apple Development identity keeps "Always Allow" valid across rebuilds.
# Tests and other binaries run unchanged. EFFORTLINE_DEV_SIGNING_IDENTITY chooses the identity;
# "-" skips signing. Release builds are signed by scripts/release-macos.sh instead.
set -euo pipefail

binary="$1"
shift
if [[ "$(basename "$binary")" == "effortline-desktop" ]]; then
  identity="${EFFORTLINE_DEV_SIGNING_IDENTITY:-$(security find-identity -v -p codesigning |
    sed -n 's/.*"\(Apple Development: [^"]*\)".*/\1/p' | head -1)}"
  if [[ -n "$identity" && "$identity" != "-" ]]; then
    codesign --force --sign "$identity" --identifier com.danmurphy.effortline "$binary" ||
      echo "dev-run: could not sign $binary; it runs with its ad-hoc signature" >&2
  fi
fi
exec "$binary" "$@"
