#!/usr/bin/env bash
# Builds every example at every level and prints each ROM's SHA-256, for comparing across machines.
# Usage: scripts/rom-hashes.sh path/to/sprk
set -euo pipefail

sprk="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
root="$(cd "$(dirname "$0")/.." && pwd)"
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT

hash() {
  if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

cd "$root/examples"
for ex in *.spk */; do
  ex="${ex%/}"
  if [ -d "$ex" ] && [ ! -f "$ex/sprocket.toml" ]; then
    continue
  fi
  for level in -O0 -O1 -O2 -Os -Oz -Ocycles; do
    "$sprk" build "$ex" "$level" -o "$out/rom.gb" >/dev/null
    echo "$(hash "$out/rom.gb")  $ex $level"
  done
done
