#!/usr/bin/env bash
# Installs external dev tools into tools/ (gitignored). Windows (Git Bash) only for now.
set -euo pipefail

RGBDS_VERSION=v1.0.4
SAMEBOY_VERSION=v1.0.5

root="$(cd "$(dirname "$0")/.." && pwd)"
tools="$root/tools"
mkdir -p "$tools"

fetch() {
  local name=$1 url=$2
  if [ -d "$tools/$name" ]; then
    echo "$name already installed"
    return
  fi
  echo "installing $name"
  curl -fsSL -o "$tools/$name.zip" "$url"
  mkdir "$tools/$name"
  unzip -q "$tools/$name.zip" -d "$tools/$name"
  rm "$tools/$name.zip"
}

fetch rgbds "https://github.com/gbdev/rgbds/releases/download/$RGBDS_VERSION/rgbds-win64.zip"
fetch sameboy "https://github.com/LIJI32/SameBoy/releases/download/$SAMEBOY_VERSION/sameboy_winsdl_$SAMEBOY_VERSION.zip"
