#!/usr/bin/env bash
# Usage: scripts/build_ports.sh <output-dir> [name...]
#
# Gets the programs in `toolchain/ports/ports.txt` from crates.io, checks and patches them, and
# builds them for Ristux, all at the same time.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -lt 1 ]]; then
  echo "usage: scripts/build_ports.sh <output-dir> [name...]" >&2
  exit 2
fi

output="$1"
shift
cache="${RISTUX_CRATE_CACHE:-$HOME/.cache/ristux/crates}"
work="build/ports"
mkdir -p "$output" "$cache" "$work/src" "$work/log"

# Gets the source of a crate, checks it, and changes it.
unpack() {
  local name="$1" version="$2" sha256="$3" source="$4"
  local archive="$cache/$name-$version.crate"

  if [[ ! -f "$archive" ]]; then
    curl --fail --silent --show-error --location --retry 3 --user-agent ristux-build \
      --output "$archive.part" "https://static.crates.io/crates/$name/$name-$version.crate"
    mv "$archive.part" "$archive"
  fi
  if [[ "$(shasum -a 256 "$archive" | awk '{print $1}')" != "$sha256" ]]; then
    echo "$archive is not the expected file; its checksum differs" >&2
    return 1
  fi

  rm -rf "$source"
  mkdir -p "$source"
  tar -xzf "$archive" -C "$source" --strip-components 1
  if [[ -f "toolchain/ports/$name.patch" ]]; then
    patch --silent -p1 -d "$source" <"toolchain/ports/$name.patch"
  fi
}

build() {
  local name="$1" version="$2" sha256="$3" programs="$4"
  shift 4
  local source="$work/src/$name-$version" library library_version library_sha256 owner
  unpack "$name" "$version" "$sha256" "$source"
  while read -r library library_version library_sha256 owner _; do
    if [[ "$owner" == "+$name" ]]; then
      unpack "$library" "$library_version" "$library_sha256" "$source/changed/$library"
    fi
  done <toolchain/ports/ports.txt

  # The names of all programs are known, so a package cannot add others unnoticed.
  local built="$work/bin/$name" arguments=() program
  mkdir -p "$built"
  for program in ${programs//,/ }; do
    arguments+=(--bin "$program")
  done
  # Some look for the commit that they are built from, and would find the one of Ristux.
  GIT_CEILING_DIRECTORIES="$PWD/$work/src" scripts/build_for_ristux.sh "$source" "$work/target/$name" "$built" "${arguments[@]}" "$@"
  for program in ${programs//,/ }; do
    cp -f "$built/$program" "$output/$program"
  done
}

names=() jobs=()
while read -r name version sha256 programs arguments; do
  [[ -z "$name" || "$name" == \#* || "$programs" == +* ]] && continue
  if [[ $# -gt 0 && " $* " != *" $name "* ]]; then
    continue
  fi
  # shellcheck disable=SC2086
  build "$name" "$version" "$sha256" "$programs" $arguments >"$work/log/$name.log" 2>&1 </dev/null &
  names+=("$name")
  jobs+=("$!")
done <toolchain/ports/ports.txt

status=0
for index in "${!jobs[@]}"; do
  if wait "${jobs[$index]}"; then
    echo "built ${names[$index]}"
  else
    echo "${names[$index]} could not be built:" >&2
    tail -n 40 "$work/log/${names[$index]}.log" >&2
    status=1
  fi
done
exit "$status"
