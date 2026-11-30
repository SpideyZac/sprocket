#!/usr/bin/env bash
# Installs pinned external dev tools into tools/ (gitignored).
# Supports Windows (Git Bash), macOS, and Linux x86_64.
set -euo pipefail

RGBDS_VERSION=v1.0.4
MGBA_VERSION=0.10.5

root="$(cd "$(dirname "$0")/.." && pwd)"
tools="$root/tools"
mkdir -p "$tools"

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) os=windows ;;
  Darwin) os=macos ;;
  Linux) os=linux ;;
  *) echo "unsupported OS: $(uname -s)" >&2; exit 1 ;;
esac
if [ "$os" = linux ] && [ "$(uname -m)" != x86_64 ]; then
  echo "unsupported Linux arch: $(uname -m) (only x86_64 has prebuilt tools)" >&2
  exit 1
fi

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

# download <url> <sha256> <dest file>
download() {
  curl -fsSL -o "$3" "$1"
  local actual
  actual="$(sha256 "$3")"
  if [ "$actual" != "$2" ]; then
    rm -f "$3"
    echo "checksum mismatch for $1: expected $2, got $actual" >&2
    exit 1
  fi
}

install_rgbds() {
  local dir="$tools/rgbds" base="https://github.com/gbdev/rgbds/releases/download/$RGBDS_VERSION"
  [ -d "$dir" ] && { echo "rgbds already installed"; return; }
  echo "installing rgbds $RGBDS_VERSION"
  local tmp; tmp="$(mktemp -d)"
  mkdir "$dir.partial"
  case "$os" in
    windows)
      download "$base/rgbds-win64.zip" bd1d7e386f290afd57f4ea9a7353bfcd4ae10884a94c5c1f2fc42a75db7f97e6 "$tmp/a.zip"
      unzip -q "$tmp/a.zip" -d "$dir.partial" ;;
    macos)
      download "$base/rgbds-macos.zip" 62d1669bbe3b2bf2cfc2e72076d3c8c00fc023a9cc15d458f0c723bd9d0312c4 "$tmp/a.zip"
      unzip -q "$tmp/a.zip" -d "$dir.partial" ;;
    linux)
      download "$base/rgbds-linux-x86_64.tar.xz" 3e19e50ea602e316be709160acaf0a708b1fa6d32d219ec541f244442895dbb7 "$tmp/a.tar.xz"
      tar -xJf "$tmp/a.tar.xz" -C "$dir.partial" ;;
  esac
  rm -rf "$tmp"
  mv "$dir.partial" "$dir"
}

install_mgba() {
  local dir="$tools/mgba" base="https://github.com/mgba-emu/mgba/releases/download/$MGBA_VERSION"
  [ -d "$dir" ] && { echo "mgba already installed"; return; }
  echo "installing mgba $MGBA_VERSION"
  local tmp; tmp="$(mktemp -d)"
  mkdir "$dir.partial"
  case "$os" in
    windows)
      download "$base/mGBA-$MGBA_VERSION-win64.7z" b497a57c7d9093834dadc64f33a90f7c411439c21fdb8a0143255a45ea37563a "$tmp/a.7z"
      # Windows' bundled bsdtar reads 7z; Git Bash's GNU tar does not.
      (cd "$tmp" && "$SYSTEMROOT/System32/tar.exe" -xf a.7z)
      mv "$tmp/mGBA-$MGBA_VERSION-win64"/* "$dir.partial" ;;
    macos)
      download "$base/mGBA-$MGBA_VERSION-macos.dmg" 443b490ec728293dfcde1cb9db160f73d94c457cb1864f3ce0407e60e174b09c "$tmp/a.dmg"
      hdiutil attach -quiet -nobrowse -readonly -mountpoint "$tmp/mnt" "$tmp/a.dmg"
      cp -R "$tmp/mnt/mGBA.app" "$dir.partial/"
      hdiutil detach -quiet "$tmp/mnt" ;;
    linux)
      download "$base/mGBA-$MGBA_VERSION-appimage-x64.appimage" fdf0a5c1588e1606c38315735cf48a9f9dca3573f32a3947ebc956f8297e85cd "$tmp/mgba.AppImage"
      chmod +x "$tmp/mgba.AppImage"
      # Extracted once here, so tests need no FUSE and parallel runs share one copy.
      (cd "$tmp" && ./mgba.AppImage --appimage-extract >/dev/null)
      mv "$tmp/squashfs-root" "$dir.partial/app" ;;
  esac
  rm -rf "$tmp"
  mv "$dir.partial" "$dir"
}

rm -rf "$tools"/*.partial
install_rgbds
install_mgba
