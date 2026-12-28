#!/usr/bin/env bash
# Fetches the files that run on chips, and not on the processor. Their makers allow to pass them on
# without changes, together with the license. Everything but the device works without them.
#
# Usage: scripts/fetch_firmware.sh DIRECTORY
set -euo pipefail

OUT="${1:?usage: scripts/fetch_firmware.sh DIRECTORY}"
SOURCE=https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261224

fetch() {
  local file="$OUT/$1" url="$SOURCE/$2" sum="$3"
  if ! echo "$sum  $file" | shasum -a 256 -c - >/dev/null 2>&1; then
    curl -fsSL --retry 3 -o "$file" "$url"
    echo "$sum  $file" | shasum -a 256 -c - >/dev/null || {
      echo "fetch_firmware.sh: $url is not what it was" >&2
      exit 1
    }
  fi
}

mkdir -p "$OUT"
# Wi-Fi in processors of Intel, with the radio "Jefferson Peak" (Wireless-AC 9560).
fetch iwlwifi-so-a0-jf-b0-77.ucode intel/iwlwifi/iwlwifi-so-a0-jf-b0-77.ucode \
  ae917df64eb5b155cbefff3c147c6f8fa9a30c9ab523fa31782234337be3bad0
fetch LICENCE.iwlwifi-firmware LICENSES/LICENCE.iwlwifi-firmware \
  16d5040c7cf851fc693b7542e20870935b99802533ea1bfd231c377a2305e5c5
