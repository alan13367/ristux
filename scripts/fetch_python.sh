#!/usr/bin/env bash
# Fetches Python for the image, with the loader that starts it, and compiles its library.
#
# Usage: scripts/fetch_python.sh DIRECTORY
#
# This is CPython as the project python-build-standalone builds it for Linux with musl, and the
# only part of the image in C. Python and musl come with their licenses. `docs/linux.md` says
# how it runs. To take a new version, change the three values below and the sums.
set -euo pipefail

VERSION=3.14.11
RELEASE=20261215
ALPINE=3.25.1

OUT="${1:?usage: scripts/fetch_python.sh DIRECTORY}"
SHORT="${VERSION%.*}"
PYTHON="https://github.com/astral-sh/python-build-standalone/releases/download/$RELEASE"

# fetch NAME SUM ADDRESS: gets an archive, unless it is here already.
fetch() {
  local file="$OUT/$1"
  if ! echo "$2  $file" | shasum -a 256 -c - >/dev/null 2>&1; then
    curl -fsSL --retry 3 -o "$file" "$3"
    echo "$2  $file" | shasum -a 256 -c - >/dev/null || {
      echo "fetch_python.sh: $3 is not what it was" >&2
      exit 1
    }
  fi
}

# unpack NAME: puts an archive into a new directory with its name.
unpack() {
  rm -rf "${OUT:?}/$1"
  mkdir -p "$OUT/$1"
  tar -xzf "$OUT/$1.tar.gz" -C "$OUT/$1" "${@:2}"
}

# fetch_python TARGET SUM
fetch_python() {
  fetch "$1.tar.gz" "$2" "$PYTHON/cpython-$VERSION%2B$RELEASE-$1-install_only_stripped.tar.gz"
  unpack "$1"
}

mkdir -p "$OUT"
# The same version for this computer compiles the library.
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) host=aarch64-apple-darwin
    sum=31560ea435133f1f81691492e56a84471e618ce242a835eb87e24c79c57c993c ;;
  Darwin-x86_64) host=x86_64-apple-darwin
    sum=9e108fdb39f20ebcd1e618c3ece8d34e9b98731429e5f81729c867e94604b191 ;;
  Linux-x86_64) host=x86_64-unknown-linux-gnu
    sum=af8720bd1e0d71d84f3da6cbf0d8ac93fc1bc381e868f173c880a3f134bd0b19 ;;
  Linux-aarch64) host=aarch64-unknown-linux-gnu
    sum=0d5e1d3b73331d78d11d2d8653f20fb6efb1ac2fac62845cd7fdd87dc2da2758 ;;
  *) echo "fetch_python.sh: there is no Python for this computer" >&2; exit 1 ;;
esac
fetch_python "$host" "$sum"
fetch_python x86_64-unknown-linux-musl \
  9e78ba6b59e5d13fc9055d96908a6c15611e414d89ef9513debc6e5e7159f8f4
fetch alpine.tar.gz b1382140c8e6c1b83d2aa7a1e2f1ea96d049110e9e75f79ea64af63ec0fa5a53 \
  "https://dl-cdn.alpinelinux.org/alpine/v${ALPINE%.*}/releases/x86_64/alpine-minirootfs-$ALPINE-x86_64.tar.gz"
unpack alpine ./lib/ld-musl-x86_64.so.1

from="$OUT/x86_64-unknown-linux-musl/python"
tree="$OUT/tree"
rm -rf "$tree"
mkdir -p "$tree/lib" "$tree/usr/bin" "$tree/usr/lib" "$tree/usr/share/terminfo"
cp "$OUT/alpine/lib/ld-musl-x86_64.so.1" "$tree/lib/"
cp "$from/bin/python$SHORT" "$from/bin/pip3" "$from/bin/pydoc3" "$tree/usr/bin/"
cp "$from/lib/libncursesw.so.6" "$tree/usr/lib/"
cp -R "$from/lib/python$SHORT" "$tree/usr/lib/"
# Without windows made by Tk, and without what only programs in C need.
library="$tree/usr/lib/python$SHORT"
rm -rf "$library"/{idlelib,tkinter,turtledemo,turtle.py,lib-dynload/_tkinter.*}
# What `readline` and `curses` know about terminals.
for name in ansi dumb linux screen screen-256color tmux tmux-256color vt100 vt220 xterm xterm-256color; do
  if [[ -f "$from/share/terminfo/${name:0:1}/$name" ]]; then
    mkdir -p "$tree/usr/share/terminfo/${name:0:1}"
    cp -L "$from/share/terminfo/${name:0:1}/$name" "$tree/usr/share/terminfo/${name:0:1}/"
  fi
done
# The image has no links in trees.
find "$tree" -type l -print | while read -r link; do
  echo "fetch_python.sh: $link is a link" >&2
  exit 1
done
# Users cannot write next to the library, so Python would compile it at each start. The sums in
# these files are not compared with the sources, whose times are not those of now.
"$OUT/$host/python/bin/python$SHORT" -I -m compileall -q -j 0 \
  --invalidation-mode unchecked-hash -s "$tree" -p / "$library"
