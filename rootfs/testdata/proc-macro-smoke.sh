#!/bin/sh
set -e
export HOME=/root
export PATH=/bin

cargo --version
set +e
ssh >/tmp/ssh-usage.txt 2>&1
ssh_status=$?
set -e
test "$ssh_status" -eq 255 || exit 1
echo ssh-client-ok

cp -r /usr/share/testdata/cargo-proc-macro /tmp/cargo-proc-macro
cd /tmp/cargo-proc-macro
CARGO_INCREMENTAL=0 cargo run -p proc-macro-app || exit 1
echo toolchain-smoke: done
