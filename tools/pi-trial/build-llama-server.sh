#!/usr/bin/env bash
# Build llama-server for the pi harness trial (D11). Development only; nothing here ships.
# It uses llama.cpp release b10881, the release that the Rust binding vendors, so both harnesses
# run the same inference code. Output: target/pi-trial/llama-server.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
release="b10881"
commit="22397c31a0"
work="$repo_root/target/pi-trial"
source_dir="$work/llama.cpp-$release"

mkdir -p "$work"
if [[ ! -d "$source_dir" ]]; then
  git clone --quiet --depth 1 --branch "$release" https://github.com/ggml-org/llama.cpp "$source_dir"
fi
actual="$(git -C "$source_dir" rev-parse --short=10 HEAD)"
if [[ "$actual" != "$commit" ]]; then
  printf 'llama.cpp %s is at %s, expected %s\n' "$release" "$actual" "$commit" >&2
  exit 1
fi

cmake -S "$source_dir" -B "$work/build" -DCMAKE_BUILD_TYPE=Release -DGGML_METAL=ON \
  -DLLAMA_CURL=OFF -DLLAMA_BUILD_TESTS=OFF -DLLAMA_BUILD_EXAMPLES=OFF -DBUILD_SHARED_LIBS=OFF >/dev/null
cmake --build "$work/build" --target llama-server -j 6 >/dev/null
cp "$work/build/bin/llama-server" "$work/llama-server"
printf 'Built %s\n' "$work/llama-server"
