#!/usr/bin/env bash
# Usage: scripts/update_port.sh NAME [VERSION]
#
# Takes a new version of a program in `toolchain/ports/ports.txt`, the newest one by default:
# checks that its patch still fits, changes the version and checksum, and builds it. When any of
# this fails, everything stays as it was. `make update-port NAME=...` also tests the result.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "usage: scripts/update_port.sh NAME [VERSION]" >&2
  exit 2
fi

name="$1"
version="${2:-}"
list=toolchain/ports/ports.txt
manifest=rootfs/manifest.txt
cache="${RISTUX_CRATE_CACHE:-$HOME/.cache/ristux/crates}"

line="$(grep -E "^$name " "$list" || true)"
if [[ -z "$line" ]]; then
  echo "$name is not in $list, which has: $(awk '!/^#/ && NF { printf "%s ", $1 }' "$list")" >&2
  exit 1
fi
read -r _ old_version old_sum programs _ <<<"$line"
if [[ "$programs" == +* ]]; then
  echo "$name is a library of ${programs#+}, and changes together with it, by hand" >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

ask() {
  curl --fail --silent --show-error --location --retry 3 --user-agent ristux-build "$@"
}

if [[ -z "$version" ]]; then
  ask --output "$work/crate.json" "https://crates.io/api/v1/crates/$name"
  version="$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["crate"]["max_stable_version"])' "$work/crate.json")"
fi
if [[ "$version" == "$old_version" ]]; then
  echo "$name $version is already the one in use"
  exit 0
fi

echo "$name: $old_version -> $version"
ask --output "$work/version.json" "https://crates.io/api/v1/crates/$name/$version"
expected="$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["version"]["checksum"])' "$work/version.json")"
ask --output "$work/archive" "https://static.crates.io/crates/$name/$name-$version.crate"
sum="$(shasum -a 256 "$work/archive" | awk '{ print $1 }')"
if [[ "$sum" != "$expected" ]]; then
  echo "the file is not the one that crates.io describes; its checksum differs" >&2
  exit 1
fi

if [[ -f "toolchain/ports/$name.patch" ]]; then
  mkdir "$work/source"
  tar -xzf "$work/archive" -C "$work/source" --strip-components 1
  if ! patch --dry-run -p1 -d "$work/source" <"toolchain/ports/$name.patch" >"$work/patch.log"; then
    grep -E "FAILED|can't find|No file" "$work/patch.log" >&2 || true
    echo "toolchain/ports/$name.patch does not fit $version; change it by hand" >&2
    exit 1
  fi
fi
mkdir -p "$cache"
cp "$work/archive" "$cache/$name-$version.crate"

cp "$list" "$work/list"
cp "$manifest" "$work/manifest"
python3 -I - "$list" "$manifest" "$name" "$old_version" "$old_sum" "$version" "$sum" "$programs" <<'PYTHON'
import re
import sys

list_file, manifest, name, old_version, old_sum, version, new_sum, programs = sys.argv[1:]
with open(list_file) as file:
    text = file.read()
with open(list_file, "w") as file:
    file.write(text.replace(f"{name} {old_version} {old_sum} ", f"{name} {version} {new_sum} "))
with open(manifest) as file:
    text = file.read()
for program in programs.split(","):
    pattern = rf"(?m)^(package \S+) {re.escape(old_version)} (/bin/{re.escape(program)})(?=\s|$)"
    text, count = re.subn(pattern, rf"\1 {version} \2", text)
    if not count:
        sys.exit(f"{manifest} has no package {old_version} with /bin/{program}")
with open(manifest, "w") as file:
    file.write(text)
PYTHON

if ! scripts/build_ports.sh build/ports/out "$name"; then
  cp "$work/list" "$list"
  cp "$work/manifest" "$manifest"
  echo "$name $version does not build for Ristux; $old_version stays" >&2
  exit 1
fi
echo "$name $version is built"
