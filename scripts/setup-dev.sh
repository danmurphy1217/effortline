#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

missing=()
for tool in cargo rustc pnpm; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    missing+=("$tool")
  fi
done

if ((${#missing[@]} > 0)); then
  printf 'Missing required tools: %s\n' "${missing[*]}" >&2
  printf 'Install Rust with rustup and pnpm before running this script.\n' >&2
  exit 1
fi

printf 'Fetching locked Rust dependencies...\n'
cargo fetch --locked --manifest-path "$repo_root/Cargo.toml"

printf 'Installing locked desktop dependencies...\n'
pnpm --dir "$repo_root/apps/desktop" install --frozen-lockfile

printf 'Development dependencies are ready.\n'
