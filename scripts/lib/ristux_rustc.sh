#!/usr/bin/env bash
# The compiler for Ristux, used by `scripts/build_for_ristux.sh` through RUSTC.
#
# Many crates choose their code by the name of the system and do not know Ristux. As its
# system calls and its libc are like those of Linux with musl, this tells Cargo and the crates
# that they are on that system.
set -euo pipefail

arguments=" $* "
if [[ "$arguments" == *x86_64-unknown-ristux* && ("$arguments" == *" --print=cfg "* || "$arguments" == *" --print cfg "*) ]]; then
  "$RISTUX_REAL_RUSTC" "$@" | sed '/^target_os="ristux"$/d;/^target_env=""$/d'
  exit
fi
exec "$RISTUX_REAL_RUSTC" "$@"
