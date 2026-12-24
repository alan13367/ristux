#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
RUST_VERSION="${RISTUX_RUST_VERSION:-$(cat toolchain/rust-version)}"
RUST_VERSION_RE="${RUST_VERSION//./\\.}"
QEMU_BIN="${QEMU:-qemu-system-x86_64}"
ISO_IMAGE="${ISO_IMAGE:-build/ristux.iso}"
DISK_IMAGE="${DISK_IMAGE:-build/disk.img}"
SERIAL_LOG="${RISTUX_SERIAL_LOG:-/tmp/ristux-smoke-serial.log}"
REBOOT_SERIAL_LOG="${RISTUX_REBOOT_SERIAL_LOG:-/tmp/ristux-smoke-reboot-serial.log}"
QEMU_FLAGS="${QEMU_FLAGS:-}"
REBUILD="${RISTUX_SMOKE_REBUILD:-1}"
TOOLCHAIN_ONLY="${RISTUX_SMOKE_TOOLCHAIN_ONLY:-0}"
TOOLCHAIN_COMMAND="${RISTUX_SMOKE_TOOLCHAIN_COMMAND:-tcp}"
SLEEP_SCALE="${RISTUX_SMOKE_SLEEP_SCALE:-1}"
SSHD_PORT="${RISTUX_SMOKE_SSHD_PORT:-22422}"
SSHD_PID=""
if [[ -z "$QEMU_FLAGS" ]]; then
  QEMU_FLAGS="-m 2048M -smp 4 -cpu qemu64,+smep,+smap,+umip"
fi

cleanup_smoke_sshd() {
  if [[ -n "$SSHD_PID" ]]; then
    kill "$SSHD_PID" 2>/dev/null || true
    wait "$SSHD_PID" 2>/dev/null || true
  fi
  rm -f /tmp/ristux-smoke-sshd-host-key /tmp/ristux-smoke-sshd-host-key.pub \
    /tmp/ristux-smoke-sshd.pid /tmp/ristux-ssh-repo
}
trap cleanup_smoke_sshd EXIT

rm -f "$SERIAL_LOG" "$REBOOT_SERIAL_LOG"
if [[ "$REBUILD" != "0" ]]; then
  make iso
fi

if [[ "$TOOLCHAIN_ONLY" == "1" && "$TOOLCHAIN_COMMAND" =~ ^tcgs?$ ]]; then
  sshd_bin="${SSHD:-/usr/sbin/sshd}"
  sshd_user="${RISTUX_SMOKE_SSHD_USER:-$(id -un)}"
  [[ "$sshd_user" =~ ^[a-z0-9._-]+$ ]] || {
    echo "smoke_test: SSH fixture username is not keyboard-injectable: $sshd_user" >&2
    exit 1
  }
  test -x "$sshd_bin"
  cp rootfs/testdata/ssh-smoke-id_ed25519 /tmp/ristux-smoke-sshd-host-key
  cp rootfs/testdata/ssh-smoke-id_ed25519.pub /tmp/ristux-smoke-sshd-host-key.pub
  chmod 600 /tmp/ristux-smoke-sshd-host-key
  ln -sfn "$PWD/build/testdata/cargo-git-dependency" /tmp/ristux-ssh-repo
  # The key accepted here is public in this repository, so listen only on this
  # computer. QEMU's 10.0.2.2 reaches it.
  "$sshd_bin" -D -e -f /dev/null \
    -h /tmp/ristux-smoke-sshd-host-key \
    -p "$SSHD_PORT" \
    -o ListenAddress=127.0.0.1 \
    -o "AuthorizedKeysFile=$PWD/rootfs/testdata/ssh-smoke-id_ed25519.pub" \
    -o StrictModes=no \
    -o PasswordAuthentication=no \
    -o KbdInteractiveAuthentication=no \
    -o UsePAM=no \
    -o AcceptEnv=GIT_PROTOCOL \
    -o PidFile=/tmp/ristux-smoke-sshd.pid \
    -o LogLevel=VERBOSE \
    >/tmp/ristux-smoke-sshd.log 2>&1 &
  SSHD_PID=$!
  for _ in {1..50}; do
    nc -z 127.0.0.1 "$SSHD_PORT" >/dev/null 2>&1 && break
    command sleep 0.1
  done
  nc -z 127.0.0.1 "$SSHD_PORT" >/dev/null 2>&1
fi

sleep() {
  local duration="$1"
  if [[ "$SLEEP_SCALE" != "1" ]]; then
    duration="$(awk -v duration="$duration" -v scale="$SLEEP_SCALE" \
      'BEGIN { value = duration * scale; if (value < 0.001) value = 0.001; printf "%.3f", value }')"
  fi
  command sleep "$duration"
}

QEMU_ARGS=(-cdrom "$ISO_IMAGE")
QEMU_ARGS+=($QEMU_FLAGS)
QEMU_ARGS+=(
  -drive "file=$DISK_IMAGE,if=none,id=hd0,format=raw"
  -device "virtio-blk-pci,drive=hd0"
  # Port 7 sends everything back, and port 80 gives a fixed answer.
  -netdev "user,id=net0,guestfwd=tcp:10.0.2.100:7-cmd:cat,guestfwd=tcp:10.0.2.100:80-cmd:cat rootfs/testdata/http-answer.txt"
  -device "virtio-net-pci,netdev=net0"
)

CHECK_END='_check[a-z ]*: ([0-9]+ passed|left files)'

wait_for_serial() {
  local pattern="$1"
  local timeout="$2"
  local elapsed=0
  while (( elapsed < timeout * 10 )); do
    if [[ -f "$SERIAL_LOG" ]] && grep -Eq "$pattern" "$SERIAL_LOG"; then
      return 0
    fi
    command sleep 0.1
    ((elapsed += 1))
  done
  echo "smoke_test: timed out waiting for serial pattern: $pattern" >&2
  return 1
}

# Waits until more check programs than this have ended.
wait_for_check() {
  local deadline=$((SECONDS + 180))
  while (( SECONDS < deadline )); do
    if (( $(grep -Ec "$CHECK_END" "$SERIAL_LOG") > $1 )); then
      return 0
    fi
    command sleep 0.2
  done
  echo "smoke_test: a check program does not end" >&2
  return 1
}

# Waits for the toolchain script, and stops early if it ended without finishing:
# then the log ends with the shell prompt.
wait_for_toolchain() {
  local deadline=$((SECONDS + ${RISTUX_SMOKE_CARGO_WORKSPACE_WAIT:-3600}))
  local at_prompt=0
  while (( SECONDS < deadline )); do
    grep -q 'toolchain-smoke: done' "$SERIAL_LOG" && return 0
    if [[ "$(tail -c 2 "$SERIAL_LOG")" == '$ ' ]]; then
      ((at_prompt += 1))
    else
      at_prompt=0
    fi
    if (( at_prompt >= 5 )); then
      echo "smoke_test: the toolchain script failed in the guest; end of its output:" >&2
      grep -av 'keyboard scancode' "$SERIAL_LOG" | tail -20 >&2
      return 1
    fi
    command sleep 1
  done
  echo "smoke_test: timed out waiting for the toolchain script" >&2
  return 1
}

send_text() {
  local text="$1"
  local delay="${2:-${RISTUX_SMOKE_KEY_DELAY:-0.12}}"
  local i ch
  for ((i = 0; i < ${#text}; i++)); do
    ch="${text:i:1}"
    case "$ch" in
      [a-z0-9]) printf 'sendkey %s\n' "$ch" ;;
      ' ') printf 'sendkey spc\n' ;;
      '|') printf 'sendkey alt-1\n' ;;
      '&') printf 'sendkey shift-6\n' ;;
      '$') printf 'sendkey shift-4\n' ;;
      '*') printf 'sendkey shift-bracket_right\n' ;;
      '/') printf 'sendkey shift-7\n' ;;
      ':') printf 'sendkey shift-dot\n' ;;
      "'") printf 'sendkey minus\n' ;;
      '"') printf 'sendkey shift-2\n' ;;
      '.') printf 'sendkey dot\n' ;;
      '-') printf 'sendkey slash\n' ;;
      '_') printf 'sendkey shift-slash\n' ;;
      '=') printf 'sendkey shift-0\n' ;;
      '>') printf 'sendkey shift-less\n' ;;
      '<') printf 'sendkey less\n' ;;
      '~') printf 'sendkey alt-n\n' ;;
      *) echo "smoke_test: unsupported key '$ch'" >&2; exit 1 ;;
    esac
    sleep "$delay"
  done
}

normalize_serial_noise() {
  local log="$1"
  # A progress bar goes back to the start of its line, where other text can follow.
  local tmp="${log}.normalized"
  perl -0pe 's/(keyboard scancode 0x[0-9a-fA-F]+|timer tick [0-9]+)\r?\n//g; s/\r(?!\r*\n)/\n/g' "$log" > "$tmp"
  mv "$tmp" "$log"
}

set +e
(
  set -e
  trap 'printf "quit\\n"' EXIT
  wait_for_serial 'login: ' "${RISTUX_SMOKE_BOOT_WAIT:-180}"
  sleep 2
  send_text "root"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  if [[ "$TOOLCHAIN_ONLY" == "1" ]]; then
    case "$TOOLCHAIN_COMMAND" in
      tcp) toolchain_line="tcp" ;;
      tcg|tcgs) toolchain_line="$TOOLCHAIN_COMMAND $sshd_user $SSHD_PORT" ;;
      *) toolchain_line="$TOOLCHAIN_COMMAND" ;;
    esac
    send_text "$toolchain_line"
    sleep 1
    printf 'sendkey ret\n'
    wait_for_toolchain
    printf 'quit\n'
    trap - EXIT
    exit 0
  fi
  send_text "stty -a"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text 'echo $system_profile'
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text 'echo $user_profile'
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "ansi_demo"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "touch /tmp/glob_a"
  sleep 1
  printf 'sendkey ret\n'
  sleep 2
  send_text "touch /tmp/glob_b"
  sleep 1
  printf 'sendkey ret\n'
  sleep 2
  send_text "echo /tmp/glob_*"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "echo hello"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "export foo=bar"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text 'echo "$foo baz"'
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "echo 'two words'"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "vi /home/note"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "ihello from edit"
  sleep 1
  printf 'sendkey ret\n'
  sleep 2
  printf 'sendkey esc\n'
  sleep 1
  send_text ":wq"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "cat /home/note"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "echo hello | cat"
  sleep 1
  printf 'sendkey ret\n'
  sleep 5
  send_text "cat /etc/motd"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "cat /pkg/packages.txt"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "touch /home/marker"
  sleep 1
  printf 'sendkey ret\n'
  sleep 2
  send_text "echo persisted > /home/marker"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "echo again >> /home/marker"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "cat /home/marker"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "exit"
  sleep 1
  printf 'sendkey ret\n'
  sleep 4
  send_text "alice"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "id"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text 'echo $user_profile'
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "touch /etc/foo"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "touch ~/foo"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "su"
  sleep 1
  printf 'sendkey ret\n'
  sleep 4
  send_text "id"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "sleep 60 &"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "jobs"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "fg"
  sleep 1
  printf 'sendkey ret\n'
  sleep 2
  printf 'sendkey ctrl-c\n'
  sleep 4
  send_text "echo after ctrlc"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "sleep 60"
  sleep 1
  printf 'sendkey ret\n'
  sleep 2
  printf 'sendkey ctrl-z\n'
  sleep 4
  send_text "jobs"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "bg"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "fg"
  sleep 1
  printf 'sendkey ret\n'
  sleep 2
  printf 'sendkey ctrl-c\n'
  sleep 4
  send_text "echo after ctrlz"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "ping 10.0.2.2"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "ping 127.0.0.1"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "curl_lite http://10.0.2.100/"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "loopback_check"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "sig_demo"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  for check in fs_check perm_check tty_check mem_check sys_check net_check \
    "net_check outside 10.0.2.100 7" proc_check ipc_check std_check "fs_check keep"; do
    # The end of the last one, whose name can be the beginning of this one.
    finished="$(grep -Ec "$CHECK_END" "$SERIAL_LOG" || true)"
    send_text "$check"
    sleep 1
    printf 'sendkey ret\n'
    wait_for_check "$finished"
    sleep 1
  done
  send_text "tc"
  sleep 1
  printf 'sendkey ret\n'
  wait_for_toolchain
  printf 'quit\n'
  trap - EXIT
) | "$QEMU_BIN" "${QEMU_ARGS[@]}" -display none -no-reboot \
  -serial "file:$SERIAL_LOG" -monitor stdio >/tmp/ristux-smoke-monitor.log
qemu_status=$?
set -e
if [[ $qemu_status -ne 0 ]]; then
  echo "smoke_test: first QEMU run exited with status $qemu_status; checking serial assertions" >&2
fi

if [[ "$TOOLCHAIN_ONLY" == "1" ]]; then
  normalize_serial_noise "$SERIAL_LOG"
  grep -q "TTY canonical line ready: $TOOLCHAIN_COMMAND" "$SERIAL_LOG"
  grep -Eq "cargo $RUST_VERSION_RE \([0-9a-f]+ [0-9]{4}-[0-9]{2}-[0-9]{2}\)" "$SERIAL_LOG"
  if [[ "$TOOLCHAIN_COMMAND" == "tcp" ]]; then
    grep -q "ssh-client-ok" "$SERIAL_LOG"
    grep -q "Compiling identity-macro v0.1.0" "$SERIAL_LOG"
    grep -q "^proc-macro-ok$" "$SERIAL_LOG"
  elif [[ "$TOOLCHAIN_COMMAND" =~ ^tcgs?$ ]]; then
    if [[ "$TOOLCHAIN_COMMAND" == "tcg" ]]; then
      grep -q "^cargo-local-git-ok$" "$SERIAL_LOG"
    fi
    grep -q "^cargo-ssh-git-ok$" "$SERIAL_LOG"
  fi
  grep -q "toolchain-smoke: done" "$SERIAL_LOG"
  ! grep -q "kernel panic" "$SERIAL_LOG"
  echo "Ristux toolchain smoke test passed"
  exit 0
fi

set +e
(
  set -e
  # In this subshell, wait for output of the second boot.
  SERIAL_LOG="$REBOOT_SERIAL_LOG"
  trap 'printf "quit\\n"' EXIT
  wait_for_serial 'login: ' "${RISTUX_SMOKE_BOOT_WAIT:-180}"
  sleep 2
  send_text "root"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "cat /home/marker"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "fs_check kept"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  send_text "mount"
  sleep 1
  printf 'sendkey ret\n'
  sleep 3
  printf 'quit\n'
  trap - EXIT
) | "$QEMU_BIN" "${QEMU_ARGS[@]}" -display none -no-reboot \
  -serial "file:$REBOOT_SERIAL_LOG" -monitor stdio >/tmp/ristux-smoke-reboot-monitor.log
qemu_status=$?
set -e
if [[ $qemu_status -ne 0 ]]; then
  echo "smoke_test: reboot QEMU run exited with status $qemu_status; checking serial assertions" >&2
fi

grep -q "keyboard scancode" "$SERIAL_LOG"
normalize_serial_noise "$SERIAL_LOG"
normalize_serial_noise "$REBOOT_SERIAL_LOG"

grep -q "SMP self-test passed" "$SERIAL_LOG"
grep -q "CPUs: 4 in use." "$SERIAL_LOG"
grep -q "userspace CPU(s)" "$SERIAL_LOG"
grep -q "AP 1 entering scheduler idle loop" "$SERIAL_LOG"
grep -q "Linux syscall ABI ready" "$SERIAL_LOG"
grep -Eq "Ext2 mounted (from [^[:space:]]+ )?as / with devfs, procfs, and tmpfs overlays\\." "$SERIAL_LOG"
grep -q "Networking self-test passed: DHCP, ARP, ICMP, UDP, TCP with losses." "$SERIAL_LOG"
grep -Eq "Framebuffer console self-test passed|No linear framebuffer; the console uses VGA text mode" "$SERIAL_LOG"
grep -q "VGA ANSI terminal self-test passed" "$SERIAL_LOG"
grep -q "Kernel self-test harness passed" "$SERIAL_LOG"
grep -q "init: spawning /bin/login" "$SERIAL_LOG"
grep -q "login: " "$SERIAL_LOG"
grep -q "\\$ " "$SERIAL_LOG"
grep -q "TTY canonical line ready: root" "$SERIAL_LOG"
grep -q "TTY canonical line ready: stty -a" "$SERIAL_LOG"
grep -q "speed 38400 baud; rows 25; columns 80;" "$SERIAL_LOG"
grep -q "isig icanon echo" "$SERIAL_LOG"
grep -q 'TTY canonical line ready: echo $system_profile' "$SERIAL_LOG"
grep -q "profile-system" "$SERIAL_LOG"
grep -q 'TTY canonical line ready: echo $user_profile' "$SERIAL_LOG"
grep -q "profile-root" "$SERIAL_LOG"
grep -q "TTY canonical line ready: ansi_demo" "$SERIAL_LOG"
grep -q "ansi_demo: start" "$SERIAL_LOG"
grep -q "ansi_demo: clear-home" "$SERIAL_LOG"
grep -q "ansi_demo: red" "$SERIAL_LOG"
grep -q "ansi_demo: moved" "$SERIAL_LOG"
grep -q "ansi_demo: alt-screen" "$SERIAL_LOG"
grep -q "ansi_demo: done" "$SERIAL_LOG"
grep -q "TTY canonical line ready: touch /tmp/glob_a" "$SERIAL_LOG"
grep -q "TTY canonical line ready: touch /tmp/glob_b" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo /tmp/glob_\\*" "$SERIAL_LOG"
grep -q "/tmp/glob_a /tmp/glob_b" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo hello" "$SERIAL_LOG"
grep -q "TTY canonical line ready: export foo=bar" "$SERIAL_LOG"
grep -q 'TTY canonical line ready: echo "$foo baz"' "$SERIAL_LOG"
grep -q "bar baz" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo 'two words'" "$SERIAL_LOG"
grep -q "two words" "$SERIAL_LOG"
grep -q "TTY canonical line ready: vi /home/note" "$SERIAL_LOG"
grep -q "TTY canonical line ready: cat /home/note" "$SERIAL_LOG"
grep -q "hello from edit" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo hello | cat" "$SERIAL_LOG"
grep -q "TTY canonical line ready: cat /etc/motd" "$SERIAL_LOG"
grep -q "ristux package archive path online" "$SERIAL_LOG"
grep -q "TTY canonical line ready: cat /pkg/packages.txt" "$SERIAL_LOG"
grep -q "base-files 0.1.0 /etc/motd" "$SERIAL_LOG"
grep -q "TTY canonical line ready: tc" "$SERIAL_LOG"
grep -q "rustc $RUST_VERSION" "$SERIAL_LOG"
grep -q "^x86_64-unknown-ristux$" "$SERIAL_LOG"
grep -Eq "cargo $RUST_VERSION_RE \([0-9a-f]+ [0-9]{4}-[0-9]{2}-[0-9]{2}\)" "$SERIAL_LOG"
grep -q "rustdoc $RUST_VERSION (ristux official-bootstrap stage0)" "$SERIAL_LOG"
grep -q "ristux-ld: self-test linked static ELF64 ET_EXEC" "$SERIAL_LOG"
grep -q "ristux-ld: self-test linked archive/rlib input" "$SERIAL_LOG"
grep -q "ristux-ld: self-test linked relocatable ELF64 ET_DYN" "$SERIAL_LOG"
grep -q "rust_host_probe: toolchain files ok" "$SERIAL_LOG"
grep -q "rust_host_probe: manifest ok" "$SERIAL_LOG"
grep -q "rust_host_probe: target spec ok" "$SERIAL_LOG"
grep -q "rust_host_probe: package index ok" "$SERIAL_LOG"
grep -q "rust_host_probe: environment ok" "$SERIAL_LOG"
grep -q "rust_host_probe: fd flags ok" "$SERIAL_LOG"
grep -q "rust_host_probe: file io ok" "$SERIAL_LOG"
grep -q "rust_host_probe: std syscalls ok" "$SERIAL_LOG"
grep -q "rust_host_probe: cargo fs syscalls ok" "$SERIAL_LOG"
grep -q "rust_host_probe: process signal syscalls ok" "$SERIAL_LOG"
grep -q "rust_host_probe: tls syscalls ok" "$SERIAL_LOG"
grep -q "rust_host_probe: host runtime syscalls ok" "$SERIAL_LOG"
grep -q "rust_host_probe: host platform syscalls ok" "$SERIAL_LOG"
grep -q "rust_host_probe: dir traversal ok" "$SERIAL_LOG"
grep -q "rust_host_probe: sysroot libs ok" "$SERIAL_LOG"
grep -q "rust_host_probe: process capture ok" "$SERIAL_LOG"
grep -q "rust_host_probe: memory map ok" "$SERIAL_LOG"
grep -q "rust_host_probe: clocks ok" "$SERIAL_LOG"
grep -q "rust_host_probe: clear child tid wake ok" "$SERIAL_LOG"
grep -q "rust_host_probe: exit group threads ok" "$SERIAL_LOG"
grep -q "rust_host_probe: synchronization ok" "$SERIAL_LOG"
grep -q "rust_host_probe: done" "$SERIAL_LOG"
grep -q "rustc_metadata_probe: direct status 0" "$SERIAL_LOG"
grep -Eq "rustc_metadata_probe: direct binary-bytes [1-9][0-9]*" "$SERIAL_LOG"
grep -q "rustc_metadata_probe: direct binary run ok" "$SERIAL_LOG"
grep -q "rustc_metadata_probe: hosted status 0" "$SERIAL_LOG"
grep -Eq "rustc_metadata_probe: hosted binary-bytes [1-9][0-9]*" "$SERIAL_LOG"
grep -q "rustc_metadata_probe: hosted binary run ok" "$SERIAL_LOG"
grep -Eq 'Creating binary .*`cargo-smoke` package' "$SERIAL_LOG"
grep -q '^edition = "2024"$' "$SERIAL_LOG"
grep -q "^/usr/lib/rustlib/x86_64-unknown-ristux/lib/libristux_panic.rlib$" "$SERIAL_LOG"
grep -q "Compiling cargo-smoke v0.1.0" "$SERIAL_LOG"
grep -q "Finished \`dev\` profile" "$SERIAL_LOG"
grep -q 'Running `target/debug/cargo-smoke`' "$SERIAL_LOG"
grep -q "^cargo-smoke-ok$" "$SERIAL_LOG"
grep -q "^ssh-client-ok$" "$SERIAL_LOG"
grep -q "Compiling workspace-app v0.1.0" "$SERIAL_LOG"
grep -q "workspace-build-script: build-script-ok" "$SERIAL_LOG"
grep -q "Compiling identity-macro v0.1.0" "$SERIAL_LOG"
grep -q "^proc-macro-ok$" "$SERIAL_LOG"
grep -q "name: rustc" "$SERIAL_LOG"
grep -q "  ristux-ld" "$SERIAL_LOG"
grep -q "  /bin/rustc" "$SERIAL_LOG"
grep -q "  /usr/lib/rustlib/ristux-rust-manifest.toml" "$SERIAL_LOG"
grep -q "name: cargo" "$SERIAL_LOG"
grep -q "  /bin/cargo" "$SERIAL_LOG"
grep -q "name: rustdoc" "$SERIAL_LOG"
grep -q "  /bin/rustdoc" "$SERIAL_LOG"
grep -q "name: rust-host-probe" "$SERIAL_LOG"
grep -q "  /bin/rust_host_probe" "$SERIAL_LOG"
grep -q "name: rustc-metadata-probe" "$SERIAL_LOG"
grep -q "  /bin/rustc_metadata_probe" "$SERIAL_LOG"
grep -q "toolchain-smoke: done" "$SERIAL_LOG"
grep -q "name: rust-core-libs" "$SERIAL_LOG"
grep -q "/usr/lib/rustlib/x86_64-unknown-ristux/lib/libcore-.*\\.rlib" "$SERIAL_LOG"
grep -q "/usr/lib/rustlib/x86_64-unknown-ristux/lib/liballoc-.*\\.rlib" "$SERIAL_LOG"
grep -q "/usr/lib/rustlib/x86_64-unknown-ristux/lib/libcompiler_builtins-.*\\.rlib" "$SERIAL_LOG"
if grep -Eq " (tcc|dropbear|dbclient|libc|libc-dev) " "$SERIAL_LOG"; then
  echo "unexpected C toolchain package in $SERIAL_LOG" >&2
  exit 1
fi
grep -q "TTY canonical line ready: touch /home/marker" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo persisted > /home/marker" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo again >> /home/marker" "$SERIAL_LOG"
grep -q "TTY canonical line ready: cat /home/marker" "$SERIAL_LOG"
grep -q "persisted" "$SERIAL_LOG"
grep -q "again" "$SERIAL_LOG"
grep -q "TTY canonical line ready: alice" "$SERIAL_LOG"
grep -q "uid=1000(alice) gid=1000(alice)" "$SERIAL_LOG"
grep -q "profile-alice" "$SERIAL_LOG"
grep -q "TTY canonical line ready: touch /etc/foo" "$SERIAL_LOG"
grep -q "touch: EACCES /etc/foo" "$SERIAL_LOG"
grep -q "TTY canonical line ready: touch ~/foo" "$SERIAL_LOG"
grep -q "TTY canonical line ready: su" "$SERIAL_LOG"
grep -q "uid=0(root) gid=0(root)" "$SERIAL_LOG"
grep -q "TTY canonical line ready: sleep 60 &" "$SERIAL_LOG"
grep -q "\\[1\\] Running sleep 60 &" "$SERIAL_LOG"
grep -q "TTY canonical line ready: jobs" "$SERIAL_LOG"
grep -q "TTY canonical line ready: fg" "$SERIAL_LOG"
grep -q "TTY delivered signal 2 to foreground pgrp" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo after ctrlc" "$SERIAL_LOG"
grep -q "after ctrlc" "$SERIAL_LOG"
grep -q "TTY canonical line ready: sleep 60" "$SERIAL_LOG"
grep -q "TTY delivered signal 20 to foreground pgrp" "$SERIAL_LOG"
grep -q "\\[2\\] Stopped sleep 60" "$SERIAL_LOG"
grep -q "TTY canonical line ready: bg" "$SERIAL_LOG"
grep -q "\\[2\\] Running sleep 60" "$SERIAL_LOG"
grep -q "TTY canonical line ready: echo after ctrlz" "$SERIAL_LOG"
grep -q "after ctrlz" "$SERIAL_LOG"
grep -q "TTY canonical line ready: ping 10.0.2.2" "$SERIAL_LOG"
grep -q "1 packets transmitted, 1 received" "$SERIAL_LOG"
grep -q "TTY canonical line ready: ping 127.0.0.1" "$SERIAL_LOG"
grep -q "64 bytes from 127.0.0.1" "$SERIAL_LOG"
grep -q "TTY canonical line ready: curl_lite http://10.0.2.100/" "$SERIAL_LOG"
grep -q "ristux tcp ok" "$SERIAL_LOG"
grep -q "TTY canonical line ready: loopback_check" "$SERIAL_LOG"
grep -q "loopback_check: server received" "$SERIAL_LOG"
grep -q "loopback_check: client received" "$SERIAL_LOG"
grep -q "loopback_check: done" "$SERIAL_LOG"
grep -q "TTY canonical line ready: sig_demo" "$SERIAL_LOG"
grep -q "sig_demo: handler ran" "$SERIAL_LOG"
grep -q "sig_demo: after sigreturn" "$SERIAL_LOG"
grep -Eq "^fs_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^perm_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^proc_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^ipc_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^tty_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^mem_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^sys_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -q "^fs_check: left files for the next start$" "$SERIAL_LOG"
grep -Eq "^std_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^net_check: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -Eq "^net_check outside: [0-9]+ passed, 0 failed" "$SERIAL_LOG"
grep -q "Kernel self-test harness passed" "$REBOOT_SERIAL_LOG"
grep -Eq "Ext2 mounted (from [^[:space:]]+ )?as / with devfs, procfs, and tmpfs overlays\\." "$REBOOT_SERIAL_LOG"
grep -q "TTY canonical line ready: cat /home/marker" "$REBOOT_SERIAL_LOG"
grep -q "TTY canonical line ready: mount" "$REBOOT_SERIAL_LOG"
grep -q "persisted" "$REBOOT_SERIAL_LOG"
grep -Eq "^fs_check: [0-9]+ passed, 0 failed after a restart$" "$REBOOT_SERIAL_LOG"
grep -q "on / type ext2" "$REBOOT_SERIAL_LOG"
grep -q "tmpfs on /tmp" "$REBOOT_SERIAL_LOG"
if [[ "$(grep -o "hello" "$SERIAL_LOG" | wc -l | tr -d ' ')" -lt 4 ]]; then
  echo "expected echo and pipeline output in $SERIAL_LOG" >&2
  exit 1
fi
if [[ "$(grep -o "\\$ " "$SERIAL_LOG" | wc -l | tr -d ' ')" -lt 3 ]]; then
  echo "expected prompt to return after pipeline in $SERIAL_LOG" >&2
  exit 1
fi
if grep -q "kernel panic" "$SERIAL_LOG"; then
  echo "kernel panic found in $SERIAL_LOG" >&2
  exit 1
fi
if grep -q "kernel panic" "$REBOOT_SERIAL_LOG"; then
  echo "kernel panic found in $REBOOT_SERIAL_LOG" >&2
  exit 1
fi
if grep -Eq "User page fault|userland panic|sh: (pipe|exec|fork) failed" "$SERIAL_LOG" "$REBOOT_SERIAL_LOG"; then
  echo "userspace failure found in $SERIAL_LOG or $REBOOT_SERIAL_LOG" >&2
  exit 1
fi

echo "ristux smoke test passed: $SERIAL_LOG and $REBOOT_SERIAL_LOG"
