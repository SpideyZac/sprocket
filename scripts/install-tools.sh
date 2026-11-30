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

# Accuracy test ROMs for the built-in emulator: Blargg's CPU and timing tests and dmg-acid2.
install_test_roms() {
  local dir="$tools/test-roms"
  [ -d "$dir" ] && { echo "test ROMs already installed"; return; }
  echo "installing test ROMs"
  local blargg=https://raw.githubusercontent.com/retrio/gb-test-roms/c240dd7d700e5c0b00a7bbba52b53e4ee67b5f15
  local acid=https://github.com/mattcurrie/dmg-acid2
  mkdir "$dir.partial"
  local d="$dir.partial"
  download "$blargg/cpu_instrs/individual/01-special.gb" fe61349cbaee10cc384b50f356e541c90d1bc380185716706b5d8c465a03cf89 "$d/cpu_instrs_01.gb"
  download "$blargg/cpu_instrs/individual/02-interrupts.gb" fb90b0d2b9501910c49709abda1d8e70f757dc12020ebf8409a7779bbfd12229 "$d/cpu_instrs_02.gb"
  download "$blargg/cpu_instrs/individual/03-op%20sp,hl.gb" ca553e606d9b9c86fbd318f1b916c6f0b9df0cf1774825d4361a3fdff2e5a136 "$d/cpu_instrs_03.gb"
  download "$blargg/cpu_instrs/individual/04-op%20r,imm.gb" 7686aa7a39ef3d2520ec1037371b5f94dc283fbbfd0f5051d1f64d987bdd6671 "$d/cpu_instrs_04.gb"
  download "$blargg/cpu_instrs/individual/05-op%20rp.gb" d504adfa0a4c4793436a154f14492f044d38b3c6db9efc44138f3c9ad138b775 "$d/cpu_instrs_05.gb"
  download "$blargg/cpu_instrs/individual/06-ld%20r,r.gb" 17ada54b0b9c1a33cd5429fce5b765e42392189ca36da96312222ffe309e7ed1 "$d/cpu_instrs_06.gb"
  download "$blargg/cpu_instrs/individual/07-jr,jp,call,ret,rst.gb" ab31d3daaaa3a98bdbd9395b64f48c1bdaa889aba5b19dd5aaff4ec2a7d228a3 "$d/cpu_instrs_07.gb"
  download "$blargg/cpu_instrs/individual/08-misc%20instrs.gb" 974a71fe4c67f70f5cc6e98d4dc8c096057ff8a028b7bfa9f7a4330038cf8b7e "$d/cpu_instrs_08.gb"
  download "$blargg/cpu_instrs/individual/09-op%20r,r.gb" b28e1be5cd95f22bd1ecacdd33c6f03e607d68870e31a47b15a0229033d5ba2a "$d/cpu_instrs_09.gb"
  download "$blargg/cpu_instrs/individual/10-bit%20ops.gb" 7f5b8e488c6988b5aaba8c2a74529b7c180c55a58449d5ee89d606a07c53514a "$d/cpu_instrs_10.gb"
  download "$blargg/cpu_instrs/individual/11-op%20a,(hl).gb" 0ec0cf9fda3f00becaefa476df6fb526c434abd9d4a4beac237c2c2692dac5d3 "$d/cpu_instrs_11.gb"
  download "$blargg/instr_timing/instr_timing.gb" 646067b3d6c79fda810e9c3f1cb7c0efd5abb0a7ac06437c54e65720c15d9925 "$d/instr_timing.gb"
  download "$blargg/mem_timing/individual/01-read_timing.gb" 52724532c5709e38e947eb429337c124c38bc68f373874435a7460548098b617 "$d/mem_timing_01.gb"
  download "$blargg/mem_timing/individual/02-write_timing.gb" eea92d3f4e95aab5910e0f7080916a3c42a2b8deae1ee5d45d1e3751d648f3f6 "$d/mem_timing_02.gb"
  download "$blargg/mem_timing/individual/03-modify_timing.gb" 2e9067c670ff8b45916bf321677ad04a6896d06a057dbcb82ae9f208a1ae9c34 "$d/mem_timing_03.gb"
  download "$acid/releases/download/v1.0/dmg-acid2.gb" 464e14b7d42e7feea0b7ede42be7071dc88913f75b9ffa444299424b63d1dff1 "$d/dmg-acid2.gb"
  download "https://raw.githubusercontent.com/mattcurrie/dmg-acid2/8a98ce731f96dde032ffb22ec36dc985d78fdb18/img/reference-dmg.png" ca966d50895c7efef05838590d148c2cbfd7fba57dab986f25b35b4da71abb57 "$d/dmg-acid2.png"
  mv "$dir.partial" "$dir"
}

rm -rf "$tools"/*.partial
install_rgbds
install_mgba
install_test_roms
