#!/usr/bin/env bash
# Fetches the fonts of the desktop, and unpacks what the image needs.
#
# Usage: scripts/fetch_fonts.sh DIRECTORY
#
# Inter, JetBrains Mono, and Noto Sans CJK are under the SIL Open Font License, whose text has to go
# with them. The pictures of Twemoji are under CC BY 4.0. The last two have the characters of East
# Asia, and emoji.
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

# A font that is not in an archive, and its license.
fetch_file() {
  local file="$OUT/fonts/$1/$2" url="$3" sum="$4"
  if ! echo "$sum  $file" | shasum -a 256 -c - >/dev/null 2>&1; then
    mkdir -p "$OUT/fonts/$1"
    curl -fsSL --retry 3 -o "$file" "$url"
    echo "$sum  $file" | shasum -a 256 -c - >/dev/null || {
      echo "fetch_fonts.sh: $url is not what it was" >&2
      exit 1
    }
  fi
}

mkdir -p "$OUT"
fetch inter https://github.com/rsms/inter/releases/download/v4.1/Inter-4.1.zip \
  9883fdd4a49d4fb66bd8177ba6625ef9a64aa45899767dde3d36aa425756b11e \
  LICENSE.txt extras/ttf/Inter-Regular.ttf extras/ttf/Inter-SemiBold.ttf
fetch jetbrains-mono \
  https://github.com/JetBrains/JetBrainsMono/releases/download/v2.304/JetBrainsMono-2.304.zip \
  6f6376c6ed2960ea8a963cd7387ec9d76e3f629125bc33d1fdcd7eb7012f7bbf \
  OFL.txt fonts/ttf/JetBrainsMono-{Regular,Bold,Italic,BoldItalic}.ttf
CJK=https://raw.githubusercontent.com/notofonts/noto-cjk/Sans2.004
fetch_file noto-cjk NotoSansCJK-Regular.ttc \
  https://github.com/notofonts/noto-cjk/raw/Sans2.004/Sans/OTC/NotoSansCJK-Regular.ttc \
  b76b0433203017ca80401b2ee0dd69350349871c4b19d504c34dbdd80541690a
fetch_file noto-cjk LICENSE.txt "$CJK/LICENSE" 6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2
fetch_file twemoji Twemoji.ttf \
  https://github.com/mozilla/twemoji-colr/releases/download/v0.7.0/Twemoji.Mozilla.ttf \
  6d90152ee0d29e82fe2a87793af5aa4b7ad13e6538360889e141e81ed299ee8e
fetch_file twemoji LICENSE.txt \
  https://raw.githubusercontent.com/mozilla/twemoji-colr/v0.7.0/LICENSE.md \
  64419edc28e9163204c3be73f835a8dfc34cd6c9b8f7d067bb685f119f839a99
