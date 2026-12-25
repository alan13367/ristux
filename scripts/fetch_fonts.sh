#!/usr/bin/env bash
# Fetches the fonts of the desktop, and unpacks what the image needs.
#
# Usage: scripts/fetch_fonts.sh DIRECTORY
#
# Inter and JetBrains Mono are under the SIL Open Font License, whose text has to go with them.
set -euo pipefail

OUT="${1:?usage: scripts/fetch_fonts.sh DIRECTORY}"

fetch() {
  local name="$1" url="$2" sum="$3"
  local file="$OUT/$name.zip"
  shift 3
  if ! echo "$sum  $file" | shasum -a 256 -c - >/dev/null 2>&1; then
    curl -fsSL --retry 3 -o "$file" "$url"
    echo "$sum  $file" | shasum -a 256 -c - >/dev/null || {
      echo "fetch_fonts.sh: $url is not what it was" >&2
      exit 1
    }
  fi
  mkdir -p "$OUT/fonts/$name"
  unzip -qoj "$file" "$@" -d "$OUT/fonts/$name"
}

mkdir -p "$OUT"
fetch inter https://github.com/rsms/inter/releases/download/v4.1/Inter-4.1.zip \
  9883fdd4a49d4fb66bd8177ba6625ef9a64aa45899767dde3d36aa425756b11e \
  LICENSE.txt extras/ttf/Inter-Regular.ttf extras/ttf/Inter-SemiBold.ttf
fetch jetbrains-mono \
  https://github.com/JetBrains/JetBrainsMono/releases/download/v2.304/JetBrainsMono-2.304.zip \
  6f6376c6ed2960ea8a963cd7387ec9d76e3f629125bc33d1fdcd7eb7012f7bbf \
  OFL.txt fonts/ttf/JetBrainsMono-{Regular,Bold,Italic,BoldItalic}.ttf
