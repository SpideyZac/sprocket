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

# Test files: Blargg's CPU, timing, and sound test ROMs, dmg-acid2, and hUGETracker sample songs
# from every format version.
# Bump TEST_ROMS when the set changes, so existing installs pick up the new ones.
TEST_ROMS=3
install_test_roms() {
  local dir="$tools/test-roms"
  [ "$(cat "$dir/version" 2>/dev/null)" = "$TEST_ROMS" ] && { echo "test ROMs already installed"; return; }
  rm -rf "$dir"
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
  local snd="$blargg/dmg_sound/rom_singles"
  download "$snd/01-registers.gb" c6b9fa4b9d9d26919b33ebe78a6ef19ad2df854186cf741ca2746179cc9fc3f1 "$d/dmg_sound_01.gb"
  download "$snd/02-len%20ctr.gb" 745544125a5065729cab22494a79f65c3836e4426f89e4cc43d330afe711b413 "$d/dmg_sound_02.gb"
  download "$snd/03-trigger.gb" bb11e7266a7143bafb8aa2a73ca70957c6011f36cd4e0b6aaf0678378294e75c "$d/dmg_sound_03.gb"
  download "$snd/04-sweep.gb" 58bc14541d91bb020c7761b423825b3432cfde7ee2fa4d1116126e4cb9573c7e "$d/dmg_sound_04.gb"
  download "$snd/05-sweep%20details.gb" f582ca3a0b2544b9510797d7d4dd56a17f53e000511b0ae88a6353200dcd9167 "$d/dmg_sound_05.gb"
  download "$snd/06-overflow%20on%20trigger.gb" 1a511e95e84ed6fe6077cabf451a98b4e01fdef59cadae3efbc178113eb064b1 "$d/dmg_sound_06.gb"
  download "$snd/07-len%20sweep%20period%20sync.gb" 56bf5b0c18b996929c9b052ba5a02b450cb619bb6c24cc1d34ea20951c977bf7 "$d/dmg_sound_07.gb"
  download "$snd/08-len%20ctr%20during%20power.gb" 31cb41f7be106a708ec0bc94f2a9d0b506d247cd591e9d0a2a6a960dc3bf6595 "$d/dmg_sound_08.gb"
  download "$snd/09-wave%20read%20while%20on.gb" 378b86f6a25daa16855260d7ef0c24e48146ba05df434a0b5413983a1447e875 "$d/dmg_sound_09.gb"
  download "$snd/10-wave%20trigger%20while%20on.gb" fa63c8ed7473411e54285d318e33bf23ff6d637ed2caa7555ddeaf80578e3279 "$d/dmg_sound_10.gb"
  download "$snd/11-regs%20after%20power.gb" d27dab46e8b881028723f1975328572d38e25d295289b974cd698916a0be5dab "$d/dmg_sound_11.gb"
  download "$snd/12-wave%20write%20while%20on.gb" 2efbecd2c6d40928d44f45da4f634626bcd2790165b3949aedfe377c73913774 "$d/dmg_sound_12.gb"
  local songs="https://raw.githubusercontent.com/SuperDisk/hUGETracker/3fedced393807bdc5d818fd39be59f6de0e84b60/sample-songs"
  download "$songs/Jester%20-%20FishNChips.uge" 8036d144c5292c34eb14c44f07c5a03f0aa95b804a954062f556c78b05a0128d "$d/song_v1.uge"
  download "$songs/Junichi%20Masuda%20-%20Wild%20Pokemon%20Appear.uge" 1648ee757345b6a884ae6acfa7350127031adee8a36fdc3a4c1ae25be546991f "$d/song_v1_volume.uge"
  download "$songs/SVL%20-%20UwU.uge" a4882f0c2b5793d748f1b82ff8a89f8d43ca9ec9a995f95d5d644382cc1e10e8 "$d/song_v3.uge"
  download "$songs/Arachno%20-%20A%20Sad%20Touch.uge" a94e95827cbd5c86bdf23e60f0bd816de96e9692ead8c8efe9d92412800c1247 "$d/song_v4.uge"
  download "$songs/Coffee%20Bat%20-%20Blue%20Ocean.uge" 15af09243d2603efe06f1e573415421bd56428d7ac391f2bb252b11d7cb3bc36 "$d/song_v5.uge"
  download "$songs/FADE%20-%20Microplastics%20in%20the%20Air.uge" d99c42b03928cee8b2c02161707666f57ff7ba9cebfff9868d830218410e63e4 "$d/song_v6.uge"
  download "$songs/FADE%20-%20Strap%20in%20and%20Suit%20Up.uge" b72d769f31a612c9ba6245025d294179950c5bb11bfe69b01cebe640417aad13 "$d/song_v6_tables.uge"
  download "$acid/releases/download/v1.0/dmg-acid2.gb" 464e14b7d42e7feea0b7ede42be7071dc88913f75b9ffa444299424b63d1dff1 "$d/dmg-acid2.gb"
  download "https://raw.githubusercontent.com/mattcurrie/dmg-acid2/8a98ce731f96dde032ffb22ec36dc985d78fdb18/img/reference-dmg.png" ca966d50895c7efef05838590d148c2cbfd7fba57dab986f25b35b4da71abb57 "$d/dmg-acid2.png"
  echo "$TEST_ROMS" > "$d/version"
  mv "$dir.partial" "$dir"
}

rm -rf "$tools"/*.partial
install_rgbds
install_mgba
install_test_roms
