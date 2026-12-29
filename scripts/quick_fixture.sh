#!/usr/bin/env bash
set -euo pipefail
# In UTF-8 locales [a-z] also matches capitals, which breaks send_text.
export LC_ALL=C

cd "$(dirname "$0")/.."
RUST_VERSION="${RISTUX_RUST_VERSION:-$(cat toolchain/rust-version)}"
RUST_VERSION_RE="${RUST_VERSION//./\\.}"

SCENARIO="${1:-boot}"
QEMU_BIN="${QEMU:-qemu-system-x86_64}"
ISO_IMAGE="${ISO_IMAGE:-build/ristux.iso}"
DISK_IMAGE="${DISK_IMAGE:-build/disk.img}"
SERIAL_LOG="${RISTUX_QUICK_SERIAL_LOG:-/tmp/ristux-quick-${SCENARIO}.log}"
QEMU_FLAGS="${QEMU_FLAGS:-}"
BOOT_TIMEOUT="${RISTUX_QUICK_BOOT_TIMEOUT:-300}"
# How long a key is held, in milliseconds. The next one comes as long after it.
KEY_HOLD="${RISTUX_QUICK_KEY_HOLD:-6}"
# How long something that was typed may take when nothing says that it is done. A prompt ends
# this early, and so does a step that waits for something itself.
COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-4}"
TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-120}"
# Something that is missing should not hold up the others for long.
EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-300}"
# With keys in a program on the first console: they are done when nothing new came for so long.
KEYS_QUIET=0
REBUILD="${RISTUX_QUICK_REBUILD:-1}"

# This one starts its own computers, from the media that people get.
if [[ "$SCENARIO" == install ]]; then
  if [[ "$REBUILD" != 0 ]]; then
    make usb-image installer-iso
  fi
  status=0
  . scripts/lib/at_once.sh
  printf '%s\n' "uefi usb.img" "beside usb.img" "bios installer.iso" "cancel usb.img" \
    "bios-encrypted installer.iso" \
    "answers usb.img" "answers-beside usb.img" |
    xargs -L 1 -P "$(at_once 4)" sh -c 'python3 -I scripts/check_install.py "$0" "build/ristux-$1"' || status=1
  exit "$status"
fi

if [[ -z "$QEMU_FLAGS" ]]; then
  QEMU_FLAGS="-m 2048M -smp 4 -cpu max"
fi

COMMANDS=()
EXPECTS=()
# The only end of the system that is fine, if any.
PANIC=""
# What must not be in the log, if anything.
NEVER=""
case "$SCENARIO" in
  boot)
    COMMANDS=("true")
    EXPECTS=(
      "Kernel self-test harness passed"
      "userspace CPU(s)"
      "TTY canonical line ready: root"
    )
    ;;
  autocomplete)
    KEYS_QUIET=0.25
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "__text ec"
      "__sendkey tab"
      "__text autocomplete-command-ok"
      "__sendkey ret"
      "echo auto-data > /tmp/auto_file"
      "__text cat /tmp/auto_f"
      "__sendkey tab"
      "__sendkey ret"
      "__text cat /et"
      "__sendkey tab"
      "__text os-release"
      "__sendkey ret"
    )
    EXPECTS=(
      "^autocomplete-command-ok$"
      "^auto-data$"
      "^NAME=.Ristux.$"
    )
    ;;
  line-edit)
    KEYS_QUIET=0.25
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.5}"
    COMMANDS=(
      "__text echo ab"
      "__sendkey left"
      "__sendkey right"
      "__text c"
      "__sendkey ret"
      "__text echo hllo"
      "__sendkey left"
      "__sendkey left"
      "__sendkey left"
      "__text e"
      "__sendkey ret"
      "__sendkey up"
      "__sendkey ret"
      "__sendkey up"
      "__sendkey down"
      "__text echo down-ok"
      "__sendkey ret"
    )
    EXPECTS=(
      "^abc$"
      "^hello$"
      "^down-ok$"
    )
    ;;
  session)
    # What somebody does who logs in: files, an editor, another user, jobs, and the network. The
    # system starts twice, and the second time everything has to be there.
    QEMU_NETWORK="user,id=net0,guestfwd=tcp:10.0.2.100:80-cmd:cat rootfs/testdata/http-answer.txt"
    KEYS_QUIET=0.25
    COMMANDS=(
      "stty -a"
      'echo $system_profile'
      'echo $user_profile'
      "touch /tmp/glob_a"
      "touch /tmp/glob_b"
      "echo /tmp/glob_*"
      "echo hello"
      "export foo=bar"
      'echo "$foo baz"'
      "echo 'two words'"
      "vi /home/note" "__wait 1"
      "__text ihello from edit" "__sendkey ret" "__sendkey esc" "__text :wq" "__sendkey ret" "__prompt"
      "cat /home/note"
      "echo piped | cat"
      "cat /etc/motd"
      "pkg list" "__prompt"
      "touch /home/marker"
      "echo persisted > /home/marker"
      "echo again >> /home/marker"
      "cat /home/marker"
      "exit" "__wait 2"
      "alice" "__prompt"
      "id"
      'echo $user_profile'
      "touch /etc/foo"
      "touch ~/foo; echo own file \$?"
      "su" "__prompt"
      "id"
      "sleep 60 &"
      "jobs"
      "fg" "__wait 1" "__sendkey ctrl-c" "__prompt"
      "echo after ctrlc"
      "sleep 60" "__wait 1" "__sendkey ctrl-z" "__prompt"
      "jobs"
      "bg"
      "fg" "__wait 1" "__sendkey ctrl-c" "__prompt"
      "echo after ctrlz"
      "ping -c 1 10.0.2.2" "__prompt"
      "ping -c 1 127.0.0.1" "__prompt"
      "curl http://10.0.2.100/" "__prompt"
      "fs_check keep" "__expect fs_check: " "__prompt"
    )
    EXPECTS=(
      "SMP self-test passed"
      "CPUs: 4 in use\\."
      "userspace CPU(s)"
      "AP 1 entering scheduler idle loop"
      "Linux syscall ABI ready"
      "Ext2 mounted from /dev/vda as / with devfs, procfs, and tmpfs overlays\\."
      "Networking self-test passed: ARP, IPv6, ICMP, UDP, TCP with losses\\."
      "Framebuffer console self-test passed\\|No linear framebuffer; the console uses VGA text mode"
      "Console self-test passed\\."
      "Kernel self-test harness passed"
      "init: spawning /bin/login"
      "TTY canonical line ready: root"
      "speed 38400 baud; rows 50; columns 160;"
      "isig icanon iexten echo"
      "^profile-system$"
      "^profile-root$"
      "^/tmp/glob_a /tmp/glob_b$"
      "^hello$"
      "^bar baz$"
      "^two words$"
      "^hello from edit$"
      "^piped$"
      "ristux package archive path online"
      "^base-files 0\\.1\\.0$"
      "^persisted$"
      "^again$"
      "TTY canonical line ready: alice"
      "uid=1000(alice) gid=1000(alice)"
      "^profile-alice$"
      "touch: cannot touch '/etc/foo': Permission denied"
      "^own file 0$"
      "uid=0(root) gid=0(root)"
      "\\[1\\]+  Running  *sleep 60 &"
      "TTY delivered signal 2 to foreground pgrp"
      "^after ctrlc$"
      "TTY delivered signal 20 to foreground pgrp"
      "\\[1\\]+  Stopped  *sleep 60"
      "\\[1\\]+ sleep 60 &"
      "^after ctrlz$"
      "1 packets transmitted, 1 received"
      "64 bytes from 10\\.0\\.2\\.2"
      "64 bytes from 127\\.0\\.0\\.1"
      "ristux tcp ok"
      "^fs_check: left files for the next start$"
    )
    # Nothing here is in C.
    NEVER=" (tcc|dropbear|dbclient|libc|libc-dev) "
    ;;
  toolchain-smoke)
    # The compiler and Cargo at work: "tc" with all, "tcp" with procedural macros, and "tcg" and
    # "tcgs" with a server for Git, which scripts/smoke_test.sh starts.
    line="${2:-tc}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-3600}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-3600}"
    QEMU_NETWORK="user,id=net0"
    # The script ends at the first error, and then there is a prompt, too.
    COMMANDS=("$line" "__prompt")
    EXPECTS=(
      "^cargo $RUST_VERSION_RE ([0-9a-f]* [0-9-]*)"
      "^toolchain-smoke: done$"
    )
    case "$line" in
      tc)
        EXPECTS+=(
          "^rustc $RUST_VERSION_RE"
          "^rustdoc $RUST_VERSION_RE ([0-9a-f]* [0-9-]*)"
          "^x86_64-unknown-ristux$"
          "ristux-ld: self-test linked static ELF64 ET_EXEC"
          "ristux-ld: self-test linked archive/rlib input"
          "ristux-ld: self-test linked relocatable ELF64 ET_DYN"
          "^toolchain.sh: [0-9]* passed, 0 failed$"
          'Creating binary .*`cargo-smoke` package'
          '^edition = "2024"$'
          "Compiling cargo-smoke v0\\.1\\.0"
          'Finished `dev` profile'
          'Running `target/debug/cargo-smoke`'
          "^cargo-smoke-ok$"
          "Compiling workspace-app v0\\.1\\.0"
          "workspace-build-script: build-script-ok"
          "^cargo-local-git-ok$"
          "^name: rustc$"
          "^name: cargo$"
          "^name: rust-std-libs$"
          "^needs: .*ristux-ld$"
          "^/usr/lib/rustlib/x86_64-unknown-ristux/lib/libcore-.*\\.rlib"
          "^/usr/lib/rustlib/x86_64-unknown-ristux/lib/liballoc-.*\\.rlib"
          "^/usr/lib/rustlib/x86_64-unknown-ristux/lib/libcompiler_builtins-.*\\.rlib"
        )
        ;;
      "tcg "*) EXPECTS+=("^cargo-local-git-ok$") ;;
    esac
    case "$line" in
      tc | tcp)
        EXPECTS+=("^ssh-client-ok$" "Compiling identity-macro v0\\.1\\.0" "^proc-macro-ok$")
        ;;
      tcg*) EXPECTS+=("^cargo-ssh-git-ok$") ;;
    esac
    ;;
  ext2-reboot)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    COMMANDS=("fs_check keep" "__expect fs_check: ")
    EXPECTS=("^fs_check: left files for the next start$")
    ;;
  commands)
    # What ordinary commands do, compared with Linux. See docs/commands.md.
    COMMANDS=("command_check /usr/share/testdata/commands/*.txt" "__expect  passed, " "__prompt")
    EXPECTS=("^command_check: [0-9]* passed, 0 failed$")
    ;;
  git)
    # Many files at once, and files that change right after `git` has read them.
    COMMANDS=("git_check" "__expect git.sh: " "__prompt")
    EXPECTS=("^git.sh: [0-9]* passed, 0 failed$")
    ;;
  python)
    # Python, which is the only program of the image that was made for Linux.
    COMMANDS=("python_check" "__expect python.py: " "__prompt")
    EXPECTS=("^python.py: [0-9]* passed, 0 failed$")
    ;;
  documentation)
    # What the system says about itself, about missing commands, and about crashes.
    COMMANDS=("documentation_check" "__expect documentation.sh: " "__prompt")
    EXPECTS=("^documentation.sh: [0-9]* passed, 0 failed$")
    ;;
  yawl)
    # Yawl with a stand-in for a model, which asks it to write, compile, run, and change a
    # program.
    QEMU_NETWORK="user,id=net0,guestfwd=tcp:10.0.2.100:80-cmd:python3 -I scripts/stand_in_model.py"
    COMMANDS=(
      "mkdir -p ~/.yawl; cp /usr/share/testdata/yawl.json ~/.yawl/config.json; cd /tmp"
      "yawl --json --no-stdin -m stand-in:test Go > yawl.out; echo status-\$?" "__prompt"
      "jq -r '.status, .tool_calls, .tool_errors, .text' yawl.out"
      "yawl --version; sleep 2; echo later-\$(pgrep -c -f 'sleep 50[0]')" "__prompt"
    )
    EXPECTS=(
      "^status-0$"
      "^completed$"
      "^7$"
      "^1$"
      "^hello from an agent$"
      "println!(\"goodbye from an agent\");"
      "^to-stderr$"
      "exit code: 3"
      "config.json: No such file or directory"
      "^stays$"
      "^left-1$"
      "^later-0$"
      "^yawl [0-9]"
    )
    ;;
  models)
    # The model service, with a stand-in for a provider.
    QEMU_NETWORK="user,id=net0,guestfwd=tcp:10.0.2.100:80-cmd:python3 -I scripts/stand_in_model.py"
    COMMANDS=("models_check" "__expect models.sh: " "__prompt")
    EXPECTS=("^models.sh: [0-9]* passed, 0 failed$")
    ;;
  services)
    # Services with the files of systemd, timers, and the journal. The second time, it looks at how
    # they have ended with the system, and started again.
    COMMANDS=(
      "services_check" "__expect services.sh: " "__prompt"
      "poweroff"
    )
    EXPECTS=("^services.sh: [0-9]* passed, 0 failed$" "Powering off\\.")
    ;;
  clock)
    # The clock, with a time server of its own.
    COMMANDS=("clock_check" "__expect clock.sh: " "__prompt")
    EXPECTS=("^clock.sh: [0-9]* passed, 0 failed$")
    ;;
  ssh)
    # The server and all clients of SSH, on one computer.
    COMMANDS=("ssh_check" "__expect ssh.sh: " "__prompt")
    EXPECTS=("^ssh.sh: [0-9]* passed, 0 failed$")
    ;;
  rsync)
    # Copies here, and between two sides.
    COMMANDS=("rsync_check" "__expect rsync.sh: " "__prompt")
    EXPECTS=("^rsync.sh: [0-9]* passed, 0 failed, [0-9]* s$")
    ;;
  tracing)
    # Programs that watch others.
    COMMANDS=(
      "trace_check" "__expect trace_check: " "__prompt"
      "strace_check" "__expect strace.sh: " "__prompt"
    )
    EXPECTS=("^trace_check: [0-9]* passed, 0 failed$" "^strace.sh: [0-9]* passed, 0 failed, [0-9]* s$")
    ;;
  cron)
    # Commands at certain times.
    COMMANDS=("cron_check" "__expect cron.sh: " "__prompt")
    EXPECTS=("^cron.sh: [0-9]* passed, 0 failed$")
    ;;
  sessions)
    # Terminals that stay, with one tmux that looks at another.
    COMMANDS=(
      "tmux_check" "__expect tmux.sh: " "__prompt"
      "tmux new -d -s stays 'sleep 8; echo it-went-on > /root/after; sleep 1000'"
      "exit" "__expect login: " "root" "__prompt"
      "until [ -s /root/after ]; do sleep 1; done; cat /root/after; tmux ls -F 'still #S'"
      "__expect still stays" "__prompt"
    )
    EXPECTS=("^tmux.sh: [0-9]* passed, 0 failed$" "^it-went-on")
    ;;
  requests)
    # A program asks, and only the keyboard can answer, on a console of its own.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "requests_check"
      "__expect ready 1" "__wait 2"
      "__sendkey ctrl-alt-f8" "__wait 2" "__text y" "secret"
      "__expect ready 2" "__wait 2"
      "__sendkey ctrl-alt-f8" "__wait 2" "__text n" "not now"
      "__expect ready 3" "__wait 2"
      "__sendkey ctrl-alt-f8" "__wait 6" "__text y" "secret"
      "__expect ready 4" "__wait 2"
      "__sendkey ctrl-alt-f8" "__wait 2" "__text y" "secret"
      "__expect ready 5" "__wait 2"
      "__sendkey ctrl-alt-f8" "__wait 2" "__text y"
      "guess1" "__wait 3" "guess2" "__wait 3" "guess3"
      "__expect ready 6" "__wait 2"
      "__sendkey ctrl-alt-f8" "__wait 2" "__text y" "secret"
      "__expect ready 7" "__wait 2"
      "__sendkey ctrl-alt-f8" "__wait 2" "__text  " "__wait 1" "__text  " "__wait 1" "__text y" "secret"
      "__expect requests.sh: " "__prompt"
    )
    EXPECTS=("requests.sh: [0-9]* passed, 0 failed$")
    ;;
  old-cpu)
    # A processor without `xsave` and AVX. Only TLS needs more.
    QEMU_FLAGS="-m 2048M -smp 4 -cpu qemu64,+smep,+smap,+umip"
    QEMU_NETWORK="user,id=net0,guestfwd=tcp:10.0.2.100:80-cmd:cat rootfs/testdata/http-answer.txt"
    COMMANDS=(
      "proc_check" "__expect proc_check: " "__prompt"
      "rg -c root /etc/passwd"
      "curl -s https://10.0.2.100:80/; echo status-\$?"
    )
    EXPECTS=(
      "^proc_check: [0-9]* passed, 0 failed$"
      "^1$"
      "^status-35$"
    )
    ;;
  files)
    COMMANDS=(
      "fs_check" "__expect fs_check: " "__prompt"
      "crowd_check" "__expect crowd_check: " "__prompt"
    )
    EXPECTS=("^fs_check: [0-9]* passed, 0 failed$" "^crowd_check: [0-9]* passed, 0 failed$")
    ;;
  processes)
    COMMANDS=("proc_check" "__expect proc_check: " "__prompt")
    EXPECTS=("^proc_check: [0-9]* passed, 0 failed$")
    ;;
  cpus)
    # The most CPUs the kernel uses: the self-tests meet on every one of them at
    # boot, programs see 64, and proc_check pins a thread to each in turn.
    QEMU_FLAGS="-m 2048M -smp 64 -cpu max"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-600}"
    COMMANDS=("nproc" "proc_check cpus" "__expect proc_check: " "__prompt")
    EXPECTS=(
      "Kernel self-test harness passed"
      "CPUs: 64 found (ACPI MADT), 64 used at most."
      "CPUs: 64 in use."
      "SMP self-test passed: 64 CPU(s) at the same time."
      "^64$"
      "^proc_check: [0-9]* passed, 0 failed$"
    )
    ;;
  hardware)
    # What the hardware reports about itself: an NMI, an error that memory has corrected,
    # and one that ends the system.
    PANIC="kernel panic: .*/hardware_errors.rs"
    COMMANDS=(
      "__monitor mce 0 4 0x9c00000000000090 0 0x12340000 0"
      "__monitor nmi"
      "__expect Hardware: an interrupt without a reason (NMI)."
      "echo still-alive"
      "__prompt"
      "__monitor mce 0 2 0xbe0000000000010a 5 0x5678000 0"
      "__expect kernel panic: "
    )
    EXPECTS=(
      "Hardware: corrected error in the memory .CPU 0, bank 4, .*, address 0x12340000.\."
      "^still-alive"
      "^hardware: error in a cache .CPU 0, bank 2, .*, address 0x5678000., rip"
    )
    ;;
  cards)
    # Several network cards of each kind at the same time, each with a network of its own,
    # and what happens without a cable. QEMU starts `cat` for every connection to port 7,
    # which sends everything back.
    COMMANDS=("__wait 5")
    EXPECTS=()
    for number in 2 3 4 5; do
      COMMANDS+=(
        "ping -c 1 10.0.$number.2"
        "net_check outside 10.0.$number.100 7"
        "__expect net_check outside: "
        "__prompt"
      )
      EXPECTS+=("^64 bytes from 10.0.$number.2")
    done
    COMMANDS+=(
      "__monitor set_link card2 off"
      "__monitor set_link card3 off"
      "__monitor set_link card4 off"
      "__wait 2"
      'echo "without a cable: $(grep -c no_link /proc/netinfo)"'
      'echo "last cable: $(ping -c 1 10.0.5.2 | grep from)"'
      "__monitor set_link card2 on"
      "__monitor set_link card3 on"
      "__monitor set_link card4 on"
      "__monitor set_link card5 off"
      "__wait 8"
      'echo "still without a cable: $(grep -c no_link /proc/netinfo)"'
    )
    for number in 2 3 4; do
      COMMANDS+=(
        "echo again $number: \$(net_check outside 10.0.$number.100 7)"
        "__expect again $number: net_check outside: "
        "__prompt"
      )
      EXPECTS+=("^again $number: net_check outside: [0-9]* passed, 0 failed$")
    done
    EXPECTS+=(
      "Network card eth0: intel, .*, without interrupts"
      "Network card eth1: intel, .*, with interrupts"
      "Network card eth2: intel, .*, with interrupts"
      "Network card eth3: virtio-net, .*, with interrupts"
      "^net_check outside: [0-9]* passed, 0 failed$"
      "^without a cable: 3$"
      "^last cable: 64 bytes from 10.0.5.2"
      "^still without a cable: 1$"
    )
    ;;
  disks)
    # Several disks of each kind at the same time, and then a system on an NVMe disk. The
    # second NVMe controller has two disks and only moves 8 KiB at a time.
    COMMANDS=("disk_check sda sdb nvme0n1 nvme1n1 nvme1n3 vdb" "__expect disk_check: " "__prompt")
    EXPECTS=(
      "^disk_check: [0-9]* passed, 0 failed$"
      "Ext2 mounted from /dev/vda as /"
    )
    ;;
  input)
    # The keyboard and the mouse of an old PC.
    # The check waits eight seconds for keys, so four of them may not take longer.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "input_check"
      "__expect input_check: "
      "__prompt"
      "input_check events"
      "__expect input_check wants: a movement"
      "__monitor mouse_move 5 -3 1"
      "__expect input_check wants: a click"
      "__monitor mouse_button 1"
      "__monitor mouse_button 0"
      "__expect input_check wants: keys"
      "__sendkey a"
      "__sendkey ret"
      "__expect input_check wants: a long key"
      "__monitor sendkey b 1000"
      "__expect input_check wants: another console"
      "__sendkey ctrl-alt-f2" "__sendkey a" "__sendkey alt-f1" "__sendkey c"
      "__expect input_check events: "
      "__prompt"
    )
    EXPECTS=(
      "^input_check: [0-9]* passed, 0 failed$"
      "^input_check events: [0-9]* passed, 0 failed$"
    )
    ;;
  usb)
    # A keyboard and a mouse behind a hub, and a tablet, which come and go.
    # The check waits eight seconds for keys, so four of them may not take longer.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "input_check"
      "__expect input_check: "
      "__prompt"
      "input_check events"
      "__expect input_check wants: a position"
      "__position 1000 2000"
      "__expect input_check wants: no tablet"
      "__monitor device_del tablet"
      "__expect input_check wants: a movement"
      "__monitor mouse_move 5 -3 1"
      "__expect input_check wants: a click"
      "__monitor mouse_button 1"
      "__monitor mouse_button 0"
      "__expect input_check wants: keys"
      "__sendkey a"
      "__sendkey ret"
      "__expect input_check wants: a long key"
      "__monitor sendkey b 1000"
      "__expect input_check wants: another console"
      "__sendkey ctrl-alt-f2" "__sendkey a" "__sendkey alt-f1" "__sendkey c"
      "__expect input_check events: "
      "__prompt"
      # Everything behind a hub goes with it.
      "__monitor device_del hub"
      "__expect USB device 1-5 removed."
      "__monitor device_add usb-hub,bus=usb.0,port=3,id=hub2"
      "__expect USB device 1-7: 0409:55aa"
      "__monitor device_add usb-hub,bus=usb.0,port=3.1,id=hub3"
      "__expect USB device 1-7.1: 0409:55aa"
      "__monitor device_add usb-kbd,bus=usb.0,port=3.1.2"
      "__expect USB device 1-7.1.2: 0627:0001"
      "echo behind two hubs"
      "__prompt"
      "display_check seat"
      "__expect display_check wants: a new device"
      "__monitor device_add usb-mouse,bus=usb.0,port=3.1.3"
      "__expect display_check: the session has the new device"
      "__prompt"
      'echo "devices: $(lsusb | grep -c QEMU)"'
      "lsusb -t"
      "lsusb -s 1:99; echo status \$?"
      "__prompt"
    )
    EXPECTS=(
      "^input_check: [0-9]* passed, 0 failed$"
      "^input_check events: [0-9]* passed, 0 failed$"
      "^behind two hubs"
      "^devices: 4$"
      "Port 002: Dev [0-9]*, If 0, Class=Human Interface Device, Driver=hid, "
      "^status 1$"
    )
    ;;
  adapter)
    # The only network is a USB adapter behind a hub, which comes and goes.
    COMMANDS=(
      "__expect this computer is 10.0.2.15"
      "ping -c 1 10.0.2.2" "__prompt"
      "net_check outside 10.0.2.100 7"
      "__expect net_check outside: "
      "__prompt"
      "__monitor device_del adapter"
      "__expect Network card eth0 removed."
      'echo "without it: $(ping -c 1 10.0.2.2 2>&1 | grep -c "from 10")"'
      "__prompt"
      "__monitor device_add usb-net,bus=usb.0,port=2,netdev=card,id=again"
      "__expect USB device 1-6: 0525:a4a2"
      "__wait 6"
      'echo "again: $(ping -c 1 10.0.2.2 | grep from)"'
      "__prompt"
    )
    EXPECTS=(
      "Network card eth0: USB ECM"
      "^64 bytes from 10.0.2.2"
      "^net_check outside: [0-9]* passed, 0 failed$"
      "^without it: 0$"
      "^again: 64 bytes from 10.0.2.2"
    )
    ;;
  sound)
    # A USB card, one that records but is not heard, and one for HD Audio. What the first and the
    # last one play is written into files, which check_tone.py listens to afterwards.
    COMMANDS=(
      "aplay -l"
      "sound_check 1"
      "__expect sound_check: "
      "__prompt"
      "for card in 0 2; do amixer -q -c \$card sset Master 100%; done"
      "speaker-test -t sine -f 1000 -l 1 > /tmp/a & speaker-test -t sine -f 400 -S 20 -l 1 > /tmp/b; wait"
      "echo both ended"
      "__expect both ended"
      "__prompt"
      "for i in 1 2 3 4 5 6 7 8; do while :; do :; done & done 2> /dev/null"
      "speaker-test -D hw:2 -t sine -f 1000 -r 44100 -l 1 > /tmp/a; echo busy ended"
      "__expect busy ended"
      "__prompt"
      'kill $(jobs -p); wait'
      "__prompt"
      'aplay -q -D hw:0 -t raw -f cd -d 9 /dev/zero 2> /tmp/chosen & aplay -q -t raw -f cd -d 6 /dev/zero; echo "moved: $?"'
      "__wait 2"
      "__monitor device_del speaker"
      "__expect moved: "
      "__prompt"
      'wait; echo "chosen: $(cat /tmp/chosen)"; ls /dev/dsp*'
      "__prompt"
      "__monitor device_add usb-audio,bus=usb.0,audiodev=none"
      "__expect USB device 1-6: 46f4:0002"
      "arecord -q -f cd -d 1 | wc -c"
      "__prompt"
    )
    EXPECTS=(
      "Sound card 0: QEMU USB Audio, plays 48000 Hz, records nothing"
      "Sound card 1: QEMU 0022, plays 48000 Hz, records 48000 Hz"
      "Sound card 2: QEMU 0012, plays 48000 Hz, records nothing"
      "^sound_check: [0-9]* passed, 0 failed$"
      "Sound card 0 removed"
      "^moved: 0$"
      "^chosen: aplay: write error: No such device$"
      "^176444$"
    )
    ;;
  hdmi)
    # Sound for a TV. The stand-in for the codec of a graphics chip lets it through only when it was told all
    # that a TV has to know, and then check_tone.py hears it. The rest needs the target.
    BOOT_OPTIONS="hdmi=stand-in ${BOOT_OPTIONS:-}"
    COMMANDS=(
      "aplay -l"
      "for card in 0 1; do amixer -q -c \$card sset Master 100%; done"
      "grep '^sound' /proc/devices.txt | cut -f 2,6,7 | tr '[:cntrl:]' ' '; echo"
      "speaker-test -t sine -f 1000 -l 1 > /tmp/a; echo first ended"
      "__expect first ended"
      "__prompt"
      "speaker-test -D hw:1 -t sine -f 1000 -l 1 > /tmp/a; echo second ended"
      "__expect second ended"
      "__prompt"
    )
    EXPECTS=(
      "Sound for \"stand-in\" at port 2"
      "Sound card 0: QEMU 0012, plays 48000 Hz, records nothing"
      "Sound card 1: HDMI, plays 48000 Hz, records nothing"
      "0  QEMU 0012 1 usual HDMI"
    )
    ;;
  load)
    # Many programs at once that use the processor, files, memory, and the network. Set the seconds with
    # RISTUX_LOAD_SECONDS; an hour or more finds what grows slowly.
    seconds="${RISTUX_LOAD_SECONDS:-60}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-$((seconds + 300))}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-$((seconds + 600))}"
    COMMANDS=("load_check $seconds" "__expect load.sh: " "__prompt")
    EXPECTS=("^load.sh: [0-9]* s, 0 failed$")
    ;;
  screen-use)
    # Programs that see and use the desktop, and a model that does. The keys here are the user.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.4}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-300}"
    QEMU_NETWORK="user,id=net0,guestfwd=tcp:10.0.2.100:80-cmd:python3 -I scripts/stand_in_model.py"
    COMMANDS=(
      "touch /tmp/said; chmod 666 /tmp/said; tail -f /tmp/said &"
      "models add --no-key free http://10.0.2.100/v1 test"
      "seat -f alice" "__wait 4" "__sendkey ctrl-alt-t" "__wait 2" "screen_check"
      "__expect user: refuse" "__wait 2" "__sendkey esc"
      "__expect user: look" "__wait 2" "__sendkey tab" "__sendkey tab" "__sendkey ret"
      "__expect user: refuse again" "__wait 2" "__sendkey esc"
      "__expect user: use" "__wait 2" "__sendkey tab" "__sendkey tab" "__sendkey tab" "__sendkey ret"
      "__expect user: refuse at last" "__wait 2" "__sendkey esc"
      "__expect user: allow again" "__wait 2" "__sendkey tab" "__sendkey tab" "__sendkey tab" "__sendkey ret"
      "__expect user: stop" "__sendkey meta_l-esc"
      "__expect screen.sh: " "__sendkey ctrl-alt-backspace" "__prompt"
    )
    EXPECTS=("^screen.sh: [0-9]* passed, 0 failed$")
    ;;
  music)
    # The player, first without a window, and then in one. check_tone.py listens to it.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    COMMANDS=(
      "amixer -q sset Master 100%; file /usr/share/sounds/tone.mp3"
      'player --no-window /usr/share/sounds/tone.mp3; echo "played: $?"'
      "__expect played: "
      "__prompt"
      'player -n /etc/passwd; echo "refused: $?"'
      "__prompt"
      "cp /usr/share/sounds/tone.mp3 /home/alice/a.mp3; cp /usr/share/sounds/tone.mp3 /home/alice/b.mp3"
      "chown alice /home/alice/*.mp3; usermod -aG audio alice; seat -f alice" "__wait 4"
      "__sendkey ctrl-alt-t" "__wait 3" "player a.mp3 &" "__wait 1"
      "__sendkey spc" "__wait 1" "__sendkey spc" "__wait 5"
      "__sendkey ctrl-alt-backspace"
      "__prompt"
    )
    EXPECTS=(
      "^Ristux – Tone (0:02)$"
      "^played: 0$"
      "^player: /etc/passwd: this format is not known$"
      "^refused: 1$"
    )
    ;;
  sticks)
    # USB sticks and a card reader with two disks and a CD, which are pulled out in the middle
    # of the work.
    COMMANDS=(
      "disk_check sdb sda sdc sdd"
      "__expect disk_check: "
      "__prompt"
      "dd if=/dev/zero of=/dev/sda bs=1M count=60; echo dd ended with \$?"
      "__wait 2"
      "__monitor device_del second"
      "__expect dd ended with 1"
      "__prompt"
      'echo "without it: $(ls /dev | grep -c "sd.$")"'
      "__prompt"
      "__monitor device_add usb-storage,bus=usb.0,port=2.2,id=again,drive=slow"
      "__wait 3"
      "echo hello > /dev/sda; sync"
      'echo "again: $(head -c 5 /dev/sda)"'
      "mkdir /tmp/stick; mount -t ext2 /dev/sdb /tmp/stick"
      'echo "mounted: $(ls /tmp/stick | grep -c bin)"'
      "__monitor device_del copy"
      "__expect Disk /dev/sdb removed."
      "umount /tmp/stick; echo umount ended with \$?"
      "__expect umount ended with 0"
      "__prompt"
      'echo "at the end: $(ls /dev | grep -c "sd.$") $(mount | grep -c stick)"'
      "__prompt"
    )
    EXPECTS=(
      "^disk_check: [0-9]* passed, 0 failed$"
      "^without it: 3$"
      "^again: hello$"
      "^mounted: [1-9]"
      "^at the end: 3 0$"
    )
    ;;
  volumes)
    # Disks to make volumes on, with FAT and exFAT.
    COMMANDS=("volumes_check vdb vdc" "__expect volumes.sh: " "__prompt")
    EXPECTS=("^volumes.sh: [0-9]* passed, 0 failed$")
    ;;
  encryption)
    # Encrypted disks, one of them made by Linux.
    COMMANDS=("encryption_check vdb vdc" "__expect encryption_check: " "__prompt")
    EXPECTS=("^encryption_check: [0-9]* passed, 0 failed$")
    ;;
  apps)
    # The programs of the desktop that have no scenario of their own, and alarms that ring.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-240}"
    COMMANDS=(
      "touch /tmp/said; chmod 666 /tmp/said; tail -f /tmp/said &"
      "seat -f alice" "__wait 4"
      "__sendkey ctrl-alt-t" "__wait 2" "apps_check >> /tmp/said 2>&1" "__expect apps.sh: "
    )
    EXPECTS=("^apps.sh: [0-9]* passed, 0 failed$")
    ;;
  automount)
    # Sticks that open by themselves, are ejected, and are pulled out.
    COMMANDS=(
      "mkfs.vfat -F 32 -n DATA /dev/sda; mkfs.exfat -q -L FOTOS /dev/sdb"
      "__prompt"
      "su alice -c 'udisksctl monitor' > /tmp/monitor &"
      "__wait 2"
      "su alice -c 'cp /etc/passwd /media/alice/DATA; echo two > /media/alice/FOTOS/two'"
      "ls -ld /media/alice /media/alice/*"
      "mount | grep media"
      "su alice -c 'eject /dev/sda'; echo eject ended with \$?"
      "__expect eject ended with 0"
      "fsck.fat -n /dev/sda; echo fsck ended with \$?"
      "__expect fsck ended with 0"
      "__monitor device_del one"
      "__expect Disk /dev/sda removed."
      "__monitor device_add usb-storage,bus=usb.0,port=1,id=again,drive=one"
      "__wait 3"
      'echo "again: $(cmp /etc/passwd /media/alice/DATA/passwd && echo the same)"'
      "su alice -c 'cd /media/alice/FOTOS; eject FOTOS'; echo busy ended with \$?"
      "__expect busy ended with 1"
      "su alice -c 'cat > /media/alice/FOTOS/x' &"
      "__wait 1"
      "__monitor device_del two"
      "__expect Disk /dev/sdb removed."
      "__wait 2"
      'echo "left: $(ls /media/alice)"'
      "su alice -c 'udisksctl unmount -b /dev/sda; udisksctl mount -b /dev/sda; udisksctl status'"
      "su alice -c 'umount /media/alice/DATA; mount /dev/sda'; echo mount ended with \$?"
      "__expect mount ended with 0"
      "__prompt"
      "cat /tmp/monitor"
      "__prompt"
    )
    EXPECTS=(
      "^drwxr-x--- .* root *alice .* /media/alice$"
      "^drwxr-xr-x .* alice *alice .* /media/alice/DATA$"
      "^/dev/sda on /media/alice/DATA type vfat (rw,nosuid,uid=1000,gid=1000,fmask=0022,dmask=0022)$"
      "^again: the same$"
      "^eject: it is used by .*[(][0-9]*[)]$"
      "^left: DATA$"
      "^Unmounted /dev/sda.$"
      "^Mounted /dev/sda at /media/alice/DATA$"
      "^sdb: FOTOS: open at /media/alice/FOTOS$"
      "^sda: DATA: closed$"
      "^sdb: removed$"
    )
    ;;
  sandboxes)
    COMMANDS=("sandbox_check" "__expect sandbox_check: " "__prompt"
      "filter_check" "__expect filter_check: " "__prompt"
      "sandbox_command_check" "__expect sandbox.sh: " "__prompt"
      "bwrap_check" "__expect bwrap.sh: " "__prompt"
      "linux_check" "__expect linux.sh: " "__prompt")
    EXPECTS=("^sandbox_check: [0-9]* passed, 0 failed$" "^filter_check: [0-9]* passed, 0 failed$"
      "^sandbox.sh: [0-9]* passed, 0 failed$" "^bwrap.sh: [0-9]* passed, 0 failed, [0-9]* s$"
      "^linux.sh: [0-9]* passed, 0 failed$")
    ;;
  undo)
    COMMANDS=("undo_check" "__expect undo_check: " "__prompt"
      "undo_command_check" "__expect undo.sh: " "__prompt")
    EXPECTS=("^undo_check: [0-9]* passed, 0 failed$" "^undo.sh: [0-9]* passed, 0 failed$")
    ;;
  damage)
    # The system finds its disk damaged, and repairs it before it starts.
    BOOT_OPTIONS="${BOOT_OPTIONS:-} root=/dev/vda init=/bin/init"
    COMMANDS=(
      "stat -c 'links: %h' /; dmesg | grep -c 'unlock: Everything is repaired'"
      "echo state: \$(od -An -tu2 -j1082 -N2 /dev/vda); fs_check" "__expect fs_check: " "__prompt"
      "touch /root/still-here; sync; mount | grep ' / '" "__prompt"
    )
    EXPECTS=(
      "Ext2: the volume is damaged, and needs a repair."
      "/bin/unlock will repair /dev/vda first."
      "init: spawning /bin/unlock"
      "^the system has found damage before"
      "^Everything is repaired."
      "^links: [12][0-9]$"
      "^1$"
      "^state: 1$"
      "^fs_check: [0-9]* passed, 0 failed$"
      "^/dev/vda on / "
    )
    ;;
  power-cuts)
    COMMANDS=("power_cut_work ${POWER_CUT_WORK:-1}" "__expect power_cut_work: done" "__prompt")
    EXPECTS=("^power_cut_work: done$")
    ;;
  ipc)
    COMMANDS=("ipc_check" "__expect ipc_check: " "__prompt")
    EXPECTS=("^ipc_check: [0-9]* passed, 0 failed$")
    ;;
  network)
    # QEMU starts `cat` for every connection to port 7, which sends everything back.
    QEMU_NETWORK="user,id=net0,guestfwd=tcp:10.0.2.100:7-cmd:cat"
    COMMANDS=(
      "ping -c 1 10.0.2.2"
      "net_check"
      "__expect net_check: "
      "net_check outside 10.0.2.100 7"
      "__expect net_check outside: "
      "__prompt"
      "ip_check"
      "__expect ip.sh: "
      "__prompt"
      "ipv6_check"
      "__expect ipv6_check: "
      "__prompt"
      "ipv6_programs_check"
      "__expect ipv6.sh: "
      "__prompt"
      "network_tools_check"
      "__expect network-tools.sh: "
      "__prompt"
    )
    EXPECTS=(
      "^64 bytes from 10.0.2.2"
      "^net_check: [0-9]* passed, 0 failed$"
      "^net_check outside: [0-9]* passed, 0 failed$"
      "^ip.sh: [0-9]* passed, 0 failed$"
      "^ipv6_check: [0-9]* passed, 0 failed$"
      "^ipv6.sh: [0-9]* passed, 0 failed$"
      "^network-tools.sh: [0-9]* passed, 0 failed$"
    )
    ;;
  firewall)
    # What the system sends to this port of the host comes back to it from outside.
    PORT=$((20000 + $$ % 20000))
    QEMU_NETWORK="user,id=net0,hostfwd=tcp:127.0.0.1:$PORT-:8081"
    COMMANDS=("firewall_check $PORT" "__expect firewall.sh: " "__prompt")
    EXPECTS=("^firewall.sh: [0-9]* passed, 0 failed$")
    ;;
  terminals)
    # A program that stays after its session must not read what the next user types.
    COMMANDS=(
      "tty_check"
      "__expect tty_check: "
      "__prompt"
      "sleep 100"
      "__wait 1"
      "__sendkey ctrl-c"
      "tty_check stay"
      "exit"
      "__wait 2"
      "root"
      "__wait 3"
      "cat /tmp/old-console"
      # The second console gets a login of its own, and the keys.
      "__sendkey ctrl-alt-f2" "__wait 1"
      "alice" "__wait 2"
      "{ tty; id -un; ps -o tty= -p \$\$; } > /tmp/second; test -w \$(tty) && echo own >> /tmp/second"
      "__wait 1"
      "__sendkey alt-f1" "__wait 1"
      "tty; cat /tmp/second | tr '\\n' ' '; echo; ps -e | grep -c login"
    )
    EXPECTS=(
      "^tty_check: [0-9]* passed, 0 failed$"
      "^/dev/tty1$"
      "^/dev/tty2 alice tty2 own $"
      "TTY delivered signal 2"
      "init: /bin/login exited; respawning"
      "^dead$"
    )
    ;;
  big-files)
    COMMANDS=("fs_check big" "__expect fs_check: " "__prompt")
    EXPECTS=("^fs_check: big files are correct$")
    ;;
  memory)
    COMMANDS=("mem_check" "__expect mem_check: " "__prompt")
    EXPECTS=("^mem_check: [0-9]* passed, 0 failed$")
    ;;
  system)
    # The service would set the clock while the check moves it, as soon as there is a network.
    COMMANDS=("systemctl stop timesync" "__prompt" "sys_check" "__expect  passed, " "__prompt")
    EXPECTS=("^sys_check: [0-9]* passed, 0 failed$")
    ;;
  break-calls)
    # For scripts/break_calls.sh, which gives the command.
    COMMANDS=("$2" "__expect  noticed, ")
    EXPECTS=("^break_check: ")
    ;;
  permissions)
    COMMANDS=("perm_check" "__expect perm_check: " "__prompt")
    EXPECTS=("^perm_check: [0-9]* passed, 0 failed$")
    ;;
  accounts)
    # `su` and `sudo`, compared with Linux.
    COMMANDS=(
      "useradd -m ana; useradd -m bob; usermod -aG sudo ana"
      "for u in ana bob; do yes secret | head -n 2 | passwd \$u; done" "__prompt"
      "command_check /usr/share/testdata/accounts.txt" "__expect  passed, " "__prompt"
      "accounts_check" "__expect accounts.sh: " "__prompt"
    )
    EXPECTS=("^command_check: [0-9]* passed, 0 failed$" "^accounts.sh: [0-9]* passed, 0 failed$")
    ;;
  pty-shell)
    COMMANDS=("pty_shell_check")
    EXPECTS=(
      "pty_shell_check: shell output ok"
      "pty_shell_check: ctrl-c ok"
      "pty_shell_check: ctrl-z ok"
      "pty_shell_check: done"
    )
    ;;
  editor)
    KEYS_QUIET=0.25
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "rm -f /tmp/editcheck.txt"
      "vi /tmp/editcheck.txt"
      "__text ialpha"
      "__sendkey ret"
      "__text beta"
      "__sendkey esc"
      "__text :wq"
      "__sendkey ret"
      "vi /tmp/editcheck.txt"
      "__text Go"
      "__text gamma"
      "__sendkey esc"
      "__text :wq"
      "__sendkey ret"
      "cat /tmp/editcheck.txt"
      "which vi"
      # Tabs stay tabs, and the end of a long line can be reached and changed.
      "printf 'all:\\n%0300d\\n' 7 > /tmp/longcheck.txt"
      "vi /tmp/longcheck.txt"
      "__text jA8"
      "__sendkey esc"
      "__text O"
      "__sendkey tab"
      "__text x"
      "__sendkey esc"
      "__text :wq"
      "__sendkey ret"
      "od -An -c /tmp/longcheck.txt | head -1"
      "tail -c 4 /tmp/longcheck.txt"
      # What cannot be read must not be replaced.
      "vi /tmp"
      # Neither may a full disk cost the old contents.
      "mkdir /root/small && cd /root/small && printf '%04090d\\n' 7 > file"
      "cksum < file > /tmp/before"
      "sandbox run -w . -d 1 -- vi file"
      "__text A0123456789"
      "__sendkey esc"
      "__text :wq"
      "__sendkey ret"
      "__text :q!"
      "__sendkey ret"
      "cksum < file | cmp - /tmp/before && echo contents kept"
      "cd; rm -r small"
    )
    EXPECTS=(
      "^alpha$"
      "^beta$"
      "^gamma$"
      "^/bin/vi$"
      "a   l   l   :  .n  .t   x  .n"
      "^078$"
      "^vi: cannot read /tmp: error 21$"
      "write failed"
      "^contents kept$"
    )
    ;;
  editor-arrows)
    KEYS_QUIET=0.25
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "rm -f /tmp/edit-arrows.txt"
      "vi /tmp/edit-arrows.txt"
      "__text ifirst"
      "__sendkey ret"
      "__text third"
      "__sendkey up"
      "__sendkey ret"
      "__text second"
      "__sendkey esc"
      "__sendkey down"
      "__text A!"
      "__sendkey esc"
      "__text :wq"
      "__sendkey ret"
      "cat /tmp/edit-arrows.txt"
    )
    EXPECTS=(
      "^first$"
      "^second$"
      "^third!$"
    )
    ;;
  editor-c)
    KEYS_QUIET=0.25
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "rm -f /tmp/hello.rs"
      "vi /tmp/hello.rs"
      "__text ifn main() {"
      "__sendkey ret"
      "__text     println!(\"hello from rust\");"
      "__sendkey ret"
      "__text }"
      "__sendkey esc"
      "__text :wq"
      "__sendkey ret"
      "cat /tmp/hello.rs"
    )
    EXPECTS=(
      "^fn main() {$"
      '^    println!("hello from rust");$'
      "^}$"
    )
    ;;
  poweroff)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.2}"
    COMMANDS=("poweroff")
    EXPECTS=(
      "^powering off$"
      "Powering off\\."
    )
    ;;
  poweroff-button)
    # Programs get the time to save what they do.
    COMMANDS=(
      "(trap 'echo saved my work; exit' TERM; echo at work; while :; do sleep 0.1; done) &"
      "__expect at work"
      "__monitor system_powerdown"
    )
    EXPECTS=(
      "^Power button: pressed\\.$"
      "^saved my work$"
      "Powering off\\."
    )
    ;;
  sd-cards)
    SCRATCH="$(mktemp -d)"
    trap 'rm -rf "$SCRATCH"' EXIT
    # A large card, an old one behind a controller without DMA, a chip, and a slot in which the
    # cards change.
    COMMANDS=(
      "disk_check mmcblk0 mmcblk1 mmcblk2"
      "__expect disk_check: "
      "__prompt"
      "__monitor change slot $SCRATCH/card raw"
      "__expect Disk /dev/mmcblk3: "
      "echo hello > /dev/mmcblk3; sync"
      'echo "found: $(head -c 5 /dev/mmcblk3)"'
      "__prompt"
      "(while head -c 1M /dev/mmcblk3 > /dev/null && printf x > /dev/mmcblk3; do :; done; echo work ended) 2> /dev/null &"
      "__wait 1"
      "__monitor eject -f slot"
      "__expect Disk /dev/mmcblk3 removed."
      "__expect work ended"
      "__monitor change slot $SCRATCH/card raw"
      "__expect Disk /dev/mmcblk3: "
      'echo "again: $(head -c 5 /dev/mmcblk3)"'
      "__prompt"
    )
    EXPECTS=(
      "^disk_check: [0-9]* passed, 0 failed$"
      "^found: hello$"
      "^again: xello$"
    )
    ;;
  screen)
    # check_screen.py looks at a picture of the screen, and `ask` at the answers of the terminal.
    SCRATCH="$(mktemp -d)"
    trap 'rm -rf "$SCRATCH"' EXIT
    COMMANDS=(
      "stty -echo raw min 0 time 5; printf '\\033[6n\\033[c\\033[18t'; dd bs=64 count=3 of=/tmp/a 2> /dev/null; stty sane; tr -d '\\033' < /tmp/a; echo ' answers'"
      "__prompt"
      "cat /usr/share/testdata/screen.txt"
      "__wait 1"
      "__monitor screendump $SCRATCH/screen.ppm"
      "__wait 1"
    )
    EXPECTS=("\\[[0-9]*;1R\\[?62;22c\\[8;50;160t answers$")
    ;;
  display)
    # Programs draw on the screen. check_picture.py compares pictures of it.
    SCRATCH="$(mktemp -d)"
    trap 'rm -rf "$SCRATCH"' EXIT
    COMMANDS=(
      "display_check" "__expect display_check: " "__prompt"
      "clear" "__wait 1" "__monitor screendump $SCRATCH/before.ppm" "__wait 0.5"
      "display_check show" "__expect display_check: a picture" "__wait 1"
      "__monitor screendump $SCRATCH/picture.ppm" "__wait 0.5"
      "__sendkey ctrl-alt-f2" "__wait 1"
      "__monitor screendump $SCRATCH/other.ppm" "__wait 0.5"
      "__sendkey alt-f1" "__wait 1"
      "__monitor screendump $SCRATCH/again.ppm" "__wait 0.5"
      "__sendkey ctrl-c" "__wait 1"
      "clear" "__wait 1" "__monitor screendump $SCRATCH/after.ppm" "__wait 1"
    )
    EXPECTS=("^display_check: [0-9]* passed, 0 failed$")
    ;;
  desktop)
    # The compositor with a program that checks it, and then with one that a user works with.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-240}"
    COMMANDS=(
      "seat -f alice /bin/desktop /bin/desktop_check" "__expect  passed, " "__prompt"
      "seat -f alice /bin/desktop /bin/desktop_check show" "__expect desktop_check: two windows"
      # A click brings the window behind to the front.
      "__monitor mouse_move -600 -400" "__monitor mouse_move 460 280"
      "__expect hears: pointer enters 0 at"
      "__monitor mouse_button 1" "__expect hears: keyboard enters 0" "__monitor mouse_button 0"
      "__sendkey shift-b" "__expect hears: key 48 Released"
      # Its title moves it, and its corner changes its size.
      "__monitor mouse_move 0 -30" "__monitor mouse_button 1" "__monitor mouse_move -100 -50"
      "__monitor mouse_button 0" "__monitor mouse_move 0 30"
      "__monitor mouse_button 1" "__monitor mouse_button 0" "__wait 0.5"
      "__monitor mouse_move 343 290" "__monitor mouse_button 1" "__monitor mouse_move 50 25"
      "__expect hears: size 0 450x325" "__monitor mouse_button 0"
      # Alt+F4 is for windows here, and not for terminals.
      "__sendkey alt-f4" "__expect hears: close 0"
      "__sendkey alt-f4" "__expect hears: close 1"
      "__prompt" 'echo "the desktop ended with $?"' "__prompt"
    )
    EXPECTS=(
      "^desktop_check: [0-9]* passed, 0 failed$"
      "^desktop_check hears: modifiers 1 16$"
      "^the desktop ended with 0$"
    )
    ;;
  window)
    # The terminal of the desktop, which starts with it. What is typed there writes into a file,
    # and the shell behind the desktop shows it. A place for a character has 9x20 pixels.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    COMMANDS=(
      "touch /tmp/said; chmod 666 /tmp/said; tail -f /tmp/said &"
      "seat -f alice /bin/desktop" "__wait 4" "__sendkey ctrl-alt-t" "__wait 2"
      "stty size >> /tmp/said" "__expect 26 90"
      'echo "$(id -un) $TERM $(tty)" >> /tmp/said' "__expect alice xterm-256color /dev/pts/"
      # A double click marks a word, and the middle button types it.
      "clear" "cat >> /tmp/said" "a copied-word" "__expect a copied-word"
      "__monitor mouse_move -600 -400" "__monitor mouse_move 260 163"
      "__click 1 2" "__wait 0.5"
      "__sendkey x" "__click 4 1" "__wait 0.5"
      "__sendkey ret" "__expect xcopied-word"
      # The clipboard is another one.
      "__click 1 1" "__wait 0.6"
      "__click 1 2" "__wait 0.5"
      "__sendkey ctrl-shift-c" "__sendkey y" "__sendkey ctrl-shift-v" "__wait 0.5"
      "__sendkey ret" "__expect ycopied-word" "__sendkey ctrl-d"
      # Much text at once, and then the program still hears its keys.
      "seq 1 200000; echo done >> /tmp/said" "__expect done"
      # A double click on the title makes the window as large as the screen.
      "__monitor mouse_move 200 -50" "__click 1 2" "__wait 1"
      "stty size >> /tmp/said" "__expect 35 140"
      # The halves of the screen, and back: from the right half to the own size, and up again.
      "__sendkey meta_l-left" "__wait 1" "stty size >> /tmp/said" "__expect 35 69"
      "__sendkey meta_l-right" "__wait 1" "stty size >> /tmp/said" "__expect 26 90"
      "__sendkey meta_l-right" "__wait 1" "stty size >> /tmp/said" "__expect 35 69"
      "__sendkey meta_l-down" "__wait 1" "__sendkey meta_l-up" "__wait 1"
      # Another terminal, and one that ends with its shell.
      "__sendkey ctrl-alt-t" "__wait 2" "tty >> /tmp/said; exit" "__expect /dev/pts/1" "__wait 1"
      # A program in the terminal hears that its window has closed.
      "trap 'echo hung up >> /tmp/said' HUP; echo ready >> /tmp/said" "__expect ready"
      "__sendkey alt-f4" "__expect hung up"
      "__sendkey ctrl-alt-backspace" "__prompt"
      'echo "the desktop ended with $?"' "__prompt"
      # This says when a program of somebody runs, because how long a login takes differs much.
      "printf 'until ps aux | grep -q \"^\$1 .*[0-9] /bin/\$2\"; do sleep 0.3; done; echo \"\$3 \$2 of \$1\" >> /tmp/said\n' > /tmp/when"
      "for i in greeter panel terminal; do u=root; [ \$i = greeter ] && u=greeter; sh /tmp/when \$u \$i first & done" "__prompt"
      # Its own console asks who is there.
      # Before somebody has logged in, no shortcut starts a program.
      "__sendkey ctrl-alt-f7" "__expect first greeter of greeter" "__wait 1.5"
      "__sendkey ctrl-alt-t" "__sendkey meta_l" "__wait 1"
      "__sendkey down" "__wait 1" "root" "__expect first panel of root" "__wait 1"
      "__sendkey ctrl-alt-t" "__expect first terminal of root" "__wait 1"
      'echo "now $(id -un)" >> /tmp/said' "__expect now root"
      "__sendkey ctrl-alt-backspace" "__wait 1" "__sendkey ctrl-alt-f1" "__wait 1"
      "ps | grep -c [t]erminal" "__prompt"
      # The next user is asked in the same way, by a program that may do nothing.
      "__sendkey ctrl-alt-f7" "__wait 4" "__sendkey ctrl-alt-t" "__wait 2" "__sendkey ctrl-alt-f1" "__wait 1"
      "ps aux | grep greeter | grep -oE '/bin/[a-z]+' | sort | uniq -c" "__prompt"
      # A password that is too old has to be replaced, and both new ones have to be the same.
      "echo first1 > /tmp/p; echo first1 >> /tmp/p; passwd alice < /tmp/p; passwd -e alice" "__prompt"
      "for i in panel terminal; do sh /tmp/when alice \$i then & done" "__prompt"
      "__sendkey ctrl-alt-f7" "__wait 1" "first1" "__wait 2" "second2" "__wait 1" "__sendkey tab"
      "second2" "__expect then panel of alice" "__wait 1"
      "__sendkey ctrl-alt-t" "__expect then terminal of alice" "__wait 1"
      'echo "then $(id -un)" >> /tmp/said' "__expect then alice"
      # Without the greeter, the terminal asks.
      "__sendkey ctrl-alt-f1" "__wait 1" "mv /bin/greeter /bin/away" "__prompt"
      "for i in panel terminal; do sh /tmp/when root \$i last & done" "__prompt"
      "__sendkey ctrl-alt-f7" "__sendkey ctrl-alt-backspace" "__wait 3" "root" "__expect last panel of root" "__wait 1"
      "__sendkey ctrl-alt-t" "__expect last terminal of root" "__wait 1" 'echo "last $(id -un)" >> /tmp/said' "__expect last root"
      "__sendkey ctrl-alt-f1" "__wait 1" "mv /bin/away /bin/greeter" "__prompt"
    )
    EXPECTS=("^the desktop ended with 0$" "^0$" "^ *1 /bin/desktop$" "^ *[1-9] /bin/greeter$")
    ;;
  spaces)
    # Workspaces, windows that share the screen, shortcuts of the user, keys that stay for the next
    # one, and the magnifier. Each terminal says what size it has.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.8}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-240}"
    COMMANDS=(
      "touch /tmp/said; chmod 666 /tmp/said; tail -f /tmp/said &"
      "printf '#!/bin/sh\necho \"\$1: \$(stty size)\" >> /tmp/said\n' > /tmp/s; chmod 755 /tmp/s"
      "c=/home/alice/.config/ristux; mkdir -p \$c; cd \$c"
      "echo '[shortcuts]' > desktop.conf; echo 'super+e = run echo mine >> /tmp/said' >> desktop.conf"
      "echo 'super+q = none' >> desktop.conf; echo '[keyboard]' >> desktop.conf; echo 'sticky = yes' >> desktop.conf"
      # Every date has another width, and moves what is beside it in the panel.
      "echo '[clock]' >> desktop.conf; echo 'date = no' >> desktop.conf"
      "chown -R alice:alice /home/alice/.config; cd; seat -f alice" "__wait 4"
      "__sendkey ctrl-alt-t" "__wait 2" "/tmp/s alone" "__expect alone: 26 90"
      # The first window has the left side, and the others are on the right.
      "__sendkey meta_l-t" "__wait 1" "/tmp/s one" "__expect one: 34 139"
      "__sendkey ctrl-alt-t" "__wait 2" "/tmp/s two" "__expect two: 34 68"
      "__sendkey ctrl-alt-t" "__wait 2" "/tmp/s three" "__expect three: 16 68"
      "__sendkey meta_l-left" "__sendkey meta_l-left" "__wait 1" "/tmp/s first" "__expect first: 34 68"
      "__sendkey meta_l-ctrl-equal" "__sendkey meta_l-ctrl-equal" "__wait 1" "/tmp/s larger" "__expect larger: 34 82"
      # A workspace has its own windows, and one can be taken there.
      "__sendkey meta_l-2" "__wait 1" "/tmp/s nobody" "__sendkey ctrl-alt-t" "__wait 2"
      "/tmp/s other" "__expect other: 26 90"
      "__sendkey meta_l-shift-1" "__wait 1" "/tmp/s fourth" "__expect fourth: 9 54"
      "__sendkey ctrl-alt-right" "__wait 1" "/tmp/s nobody" "__sendkey meta_l-pgup" "__wait 1"
      "/tmp/s back" "__expect back: 9 54"
      # The panel shows them, too.
      "__monitor mouse_move -640 -400" "__monitor mouse_move 536 389" "__monitor mouse_move 537 389"
      "__click 1 1" "__wait 1" "/tmp/s nobody" "__sendkey ctrl-alt-left" "__wait 1"
      # Without sharing, all have the size back that they had.
      "__sendkey meta_l-t" "__wait 1" "/tmp/s own" "__expect own: 26 90"
      # A shortcut of the user, and one that was taken away.
      "__sendkey meta_l-e" "__expect mine" "__sendkey meta_l-q" "__wait 1" "/tmp/s still" "__expect still: 26 90"
      # Shift waits for one key, and stays after the second time.
      "__text echo " "__sendkey shift" "__text ab" "__sendkey shift" "__sendkey shift" "__text cd"
      "__sendkey shift" "__text e" "__text  >> /" "tmp/said" "__expect AbCDe"
      # Pictures of the screen while a part of it is large.
      "__sendkey meta_l-equal" "__sendkey meta_l-equal" "__wait 1" "/tmp/s zoomed" "__expect zoomed: 26 90"
      "__sendkey meta_l-minus" "__sendkey meta_l-minus" "__wait 0.5"
      "grep -c nobody /tmp/said >> /tmp/said" "__expect 0"
      "__sendkey ctrl-alt-backspace" "__prompt" 'echo "the desktop ended with $?"' "__prompt"
    )
    EXPECTS=("^the desktop ended with 0$")
    ;;
  writing)
    # Writes text in a window, while another program changes the file, and calculates something.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-180}"
    COMMANDS=(
      "seat -f alice" "__wait 4" "__sendkey ctrl-alt-t" "__wait 3"
      'printf "one\ntwo\n" > a.txt; chmod 640 a.txt; editor a.txt & sleep 1; clear' "__wait 3"
      "__sendkey 1" "__sendkey spc" "__sendkey ctrl-s" "__wait 1"
      "__sendkey alt-tab" "__wait 1" "cp -p a.txt first; echo agent >> a.txt; sleep 3; clear" "__wait 4"
      "__sendkey alt-tab" "__wait 1" "__sendkey ctrl-end" "__sendkey 2" "__sendkey ctrl-s" "__wait 1"
      # What is not saved is not lost, and can be saved then.
      "__sendkey 3" "__sendkey ctrl-w" "__wait 1" "__sendkey esc" "__wait 1" "__sendkey ctrl-s" "__wait 1"
      "__sendkey ctrl-w" "__wait 1"
      "__sendkey meta_l" "__wait 2" "__sendkey 6" "__sendkey spc" "__sendkey 7" "__sendkey shift-1"
      "__sendkey backspace" "__sendkey backspace" "__sendkey backspace" "__sendkey shift-5"
      "__sendkey ret" "__wait 2"
      "__sendkey alt-tab" "__wait 1"
      '{ pgrep -c editor; pgrep -a calculator; } > said 2>&1; clear' "__wait 1"
      "__sendkey ctrl-alt-backspace" "__prompt"
      "cd /home/alice; cat said; stat -c 'mode %a' a.txt; paste -sd, first; paste -sd, a.txt; cd" "__prompt"
    )
    EXPECTS=(
      "^0$"
      "calculator -- 6%"
      "^mode 640$"
      "^1 one,two$"
      "^1 one,two,agent,23$"
    )
    ;;
  screenshots)
    # Pictures of the screen: all of it, one window, and a part that is pulled with the mouse.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-180}"
    COMMANDS=(
      "seat -f alice" "__wait 4" "__sendkey ctrl-alt-t" "__wait 3"
      "__sendkey print" "__wait 2" "__sendkey ret" "__wait 3"
      "__sendkey alt-print" "__wait 3"
      "__sendkey meta_l-shift-s" "__wait 2" "__monitor mouse_move -200 -100" "__wait 0.3"
      "__monitor mouse_button 1" "__wait 0.3" "__monitor mouse_move 150 60" "__monitor mouse_move 150 60"
      "__wait 0.5" "__monitor mouse_button 0" "__wait 3"
      # Escape leaves nothing behind.
      "__sendkey print" "__wait 2" "__sendkey esc" "__wait 1"
      # Only the last one stays, for the clipboard. A program cannot take pictures itself.
      'echo "there are $(pgrep -cx screenshot)" > /tmp/said; screenshot 2>> /tmp/said; echo "status $?" >> /tmp/said'
      "__wait 1" "__sendkey ctrl-alt-backspace" "__prompt"
      "cat /tmp/said; file /home/alice/Pictures/*.png | cut -d: -f2" "__prompt"
    )
    EXPECTS=(
      "^there are 1$"
      "^screenshot: press Print"
      "^status 1$"
      "^ PNG image data, 1280 x 800"
      "^ PNG image data, 8[0-9]* x 5"
      "^ PNG image data, 300 x 120"
    )
    ;;
  wifi)
    # Networks without a cable. The kernel plays the chip and some access points (wifi=test).
    BOOT_OPTIONS="wifi=test ${BOOT_OPTIONS:-}"
    COMMANDS=(
      "wifi | sed s/^/one:/" "__prompt"
      "wifi list | sed s/^/list:/" "__expect   Refuses" "__prompt"
      "wifi join 'Ristux test'" "__expect Joined Ristux test" "__prompt"
      "wifi | sed s/^/two:/" "__prompt"
      "ip addr add 10.9.8.2/24 dev wlan0" "__prompt"
      "ping -c 3 10.9.8.1" "__expect packet loss" "__prompt"
      "ping -c 1 -W 1 10.9.8.3; echo nobody: \$?" "__expect nobody: 1" "__prompt"
      # The access point ends the connection, and the program joins again.
      "ping -c 1 -W 1 10.9.8.9; echo sent away" "__expect sent away" "__wait 4" "__prompt"
      "dmesg | grep -c 'wifi: '; wifi | sed s/^/three:/" "__prompt"
      "su alice -c 'wifi leave'; wifi | sed s/^/four:/; ip addr show wlan0" "__expect does not exist" "__prompt"
      "echo | wifi join Refuses; echo refused: \$?" "__expect refused: 1" "__prompt"
      "echo long-enough | wifi join Locked; echo locked: \$?" "__expect locked: 1" "__prompt"
      "wifi join Nowhere < /dev/null; echo nowhere: \$?" "__expect nowhere: 1" "__prompt"
      "wifi off; wifi | sed s/^/five:/" "__prompt"
      "wifi on; wifi join 'Ristux test'" "__expect Joined Ristux test" "__prompt"
      "wifi | sed s/^/six:/" "__prompt"
      "ls -l /dev/wifi /etc/wifi.conf | sed s/^/ls:/" "__prompt"
      # What strangers send is read by a process without rights.
      "ps -eo user,args | grep 'wif[i] ' | sed 's/^/ps:/; s/  */ /'" "__prompt"
      "systemctl stop wifi; wifi_check" "__expect wifi_check: " "__prompt"
      "systemctl start wifi; wifi join 'Ristux test'" "__expect Joined Ristux test" "__prompt"
    )
    EXPECTS=(
      "^one:No network is joined\."
      "^list:.*Ristux test"
      "^list:.*Locked"
      "^two:Joined Ristux test (channel 6, "
      "^3 packets transmitted, 3 received, 0% packet loss"
      "^three:Joined Ristux test"
      "^four:No network is joined\."
      "^five:The radio is off\."
      "^six:Joined Ristux test"
      "^ls:crw------- .*/dev/wifi"
      "^ls:-rw------- .*/etc/wifi.conf"
      "^ps:wifi .*wifi serve"
      "^ps:root .*wifi keep"
      "^wifi_check: [0-9]* passed, 0 failed$"
    )
    ;;
  sizes)
    # The size of the screen: one that nobody confirms goes away again, and one that somebody keeps
    # is there the next time. check_sizes.py looks at how large the pictures are.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-240}"
    SCRATCH="$(mktemp -d)"
    trap 'rm -rf "$SCRATCH"' EXIT
    COMMANDS=(
      "echo first1 > /tmp/p; echo first1 >> /tmp/p; passwd alice < /tmp/p" "__expect password updated" "__prompt"
      "seat -f alice /bin/desktop /bin/settings screen" "__wait 5"
      "__monitor screendump $SCRATCH/start.ppm" "__wait 0.5"
      # 1600x1200, and nobody says that it is good.
      "__monitor mouse_move 342 -114" "__wait 0.3" "__click 1 1" "__wait 4"
      "__monitor screendump $SCRATCH/tried.ppm" "__wait 15"
      "__monitor screendump $SCRATCH/back.ppm" "__wait 0.5"
      # The same again, and the button to keep it.
      "__click 1 1" "__wait 4" "__monitor mouse_move 0 -111" "__wait 0.3" "__click 1 1" "__wait 16"
      "__monitor screendump $SCRATCH/kept.ppm" "__wait 0.5"
      "__sendkey ctrl-alt-backspace" "__prompt" "cat /home/alice/.config/ristux/desktop.conf" "__prompt"
      # A session starts with what its user has chosen, also when that is smaller.
      "sed -i s/1600x1200/1024x768/ /home/alice/.config/ristux/desktop.conf"
      "seat -f alice /bin/desktop /bin/settings screen" "__wait 5"
      "__monitor screendump $SCRATCH/small.ppm" "__wait 0.5" "__sendkey ctrl-alt-backspace" "__prompt"
      "stty size"
    )
    EXPECTS=("^size = .1600x1200@60.$" "^48 128$")
    ;;
  settings)
    # The pages of the settings that change the whole computer, with the password of a user.
    # The pointer starts in the middle. QEMU loses what is left of moves over 600.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-240}"
    COMMANDS=(
      "echo first1 > /tmp/p; echo first1 >> /tmp/p; passwd alice < /tmp/p" "__expect password updated" "__prompt"
      # Users: one more, who is an administrator. A wrong password does nothing.
      "seat -f alice /bin/desktop /bin/settings users" "__wait 5"
      "__monitor mouse_move 360 -169" "__wait 0.3" "__click 1 1" "__wait 1"
      "__text bob" "__sendkey tab" "__text second2" "__sendkey tab" "__text second2"
      "__sendkey tab" "__sendkey spc" "__sendkey tab" "__sendkey ret" "__wait 2"
      # Three commands run one after the other then, and the end of the session would stop them.
      "wrong" "__wait 4" "first1" "__wait 12" "__sendkey ctrl-alt-backspace" "__prompt"
      # The network: an address by hand.
      "seat -f alice /bin/desktop /bin/settings network" "__wait 5"
      "__monitor mouse_move 345 -231" "__wait 0.3" "__click 1 1" "__wait 1"
      "__sendkey ctrl-a" "__text 10.0.2.77" "__sendkey tab" "__sendkey tab" "__sendkey tab" "__sendkey ret"
      "__wait 2" "first1" "__wait 6" "__sendkey ctrl-alt-backspace" "__prompt"
      # A new shortcut.
      "seat -f alice /bin/desktop /bin/settings shortcuts" "__wait 5"
      "__monitor mouse_move -88 -199" "__wait 0.3" "__click 1 1" "__wait 0.5"
      "__text super+e" "__sendkey tab" "__text files" "__sendkey ret" "__wait 1"
      "__sendkey ctrl-alt-backspace" "__prompt"
      # The keyboard: another layout, which applies at once.
      "seat -f alice /bin/desktop /bin/settings keyboard" "__wait 5"
      "__monitor mouse_move 60 207" "__wait 0.3" "__click 1 1" "__wait 1"
      "__sendkey ctrl-alt-backspace" "__prompt" "settings nowhere" "__expect usage: settings"
      'echo "groups: $(id -Gn bob)"; ls -ld /home/bob'
      "su bob -c 'echo I am \$(id -un)' < /dev/null"
      'echo "address: $(ip -br address show eth0 | grep -c " 10.0.2.77/24 ")"'
      'echo "in the file: $(grep -c "address 10.0.2.77" /etc/network/interfaces)"'
      'cat /home/alice/.config/ristux/desktop.conf'
      'grep second2 /home/alice/.local/state/ristux/desktop.log; echo "found: $?"' "__prompt"
    )
    EXPECTS=(
      "^groups: bob sudo$"
      "^drwx.* bob *bob .*/home/bob$"
      "^I am bob$"
      "^address: 1$"
      "^in the file: 1$"
      "^layout = dk$"
      "^super.e = .run files.$"
      "^found: [12]$"
    )
    ;;
  shell)
    # The panel, the launcher, the settings, and the files, as a user has them.
    # A message has to come after another window has opened, so this is not free to change.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1.5}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-400}"
    COMMANDS=(
      "touch /tmp/said; chmod 666 /tmp/said; tail -f /tmp/said &"
      "echo first1 > /tmp/p; echo first1 >> /tmp/p; passwd alice < /tmp/p"
      "seat -f alice" "__wait 4"
      # The launcher finds the settings, whose button makes everything light.
      "__sendkey meta_l" "__wait 1" "settings" "__wait 2"
      "__monitor mouse_move 356 -254" "__click 1 1" "__wait 1" "__sendkey alt-f4" "__wait 0.5"
      "__sendkey meta_l" "__wait 1" "terminal" "__wait 2"
      'echo "here is $(id -un)" >> /tmp/said' "__expect here is alice"
      "cat .config/ristux/desktop.conf >> /tmp/said" "__expect style = light"
      # The same key closes the launcher, and what comes then goes to the window again.
      "__sendkey meta_l" "__wait 1" "__sendkey meta_l" "__wait 1"
      "echo typed again >> /tmp/said" "__expect typed again"
      # Other programs hear nothing about windows, and cannot cover them.
      "panel 2>> /tmp/said" "__expect only the desktop itself can start this"
      # The button of a program hides its window, and shows it again.
      "__monitor mouse_move -500 300" "__monitor mouse_move -400 266" "__click 1 1" "__wait 1"
      "echo hidden >> /tmp/said" "__wait 0.5" "__click 1 1" "__wait 1"
      "echo shown >> /tmp/said" "__expect shown"
      # A panel that crashes comes back.
      "kill -9 \$(pgrep -x panel); sleep 2; echo panels: \$(pgrep -cx panel) >> /tmp/said"
      "__expect panels: 1"
      # Nothing gets through while the screen is locked, and only the right password opens it.
      "locker() { pgrep -cf greeter.--lock; }; running() { echo \$1: \$(pgrep -cx notices) >> /tmp/said; }"
      "(sleep 2; pkill -9 greeter; sleep 2; echo locked: \$(locker) >> /tmp/said) &"
      "__sendkey meta_l-l" "__wait 1" "__sendkey ctrl-alt-backspace" "__sendkey ctrl-alt-t" "__sendkey meta_l"
      "__expect locked: 1" "echo secret >> /tmp/said" "__wait 5" "first1" "__wait 4"
      "echo open: \$(locker) \$(pgrep -cx terminal) >> /tmp/said" "__expect open: 0 1"
      # Messages have a program only while they can be seen, also after one that crashed.
      "running before" "__expect before: 0"
      "notify-send -t 2000 Title 'Some text'; sleep 1; running shown" "__expect shown: 1"
      "sleep 2; running later" "__expect later: 0"
      "notify-send -u critical Stays; sleep 1; pkill -9 notices; sleep 1; running killed" "__expect killed: 0"
      "notify-send -u critical Again; sleep 1; running again" "__expect again: 1"
      # A program in a terminal behind another window has one, too.
      "pkill notices; (sleep 3; printf '\\033]9;ready\\007'; sleep 1; running behind) & sleep 0.5"
      "__sendkey ctrl-alt-t" "__expect behind: 1" "exit" "__wait 1" "pkill notices"
      # Nothing happens while nothing happens.
      "ticks() { cat /proc/\$(pgrep -x panel)/stat /proc/\$(pgrep -x desktop)/stat | awk '{n += \$14 + \$15} END {print n}'; }"
      "sleep 1; a=\$(ticks); sleep 4; b=\$(ticks); echo idle: \$((b - a < 3)) >> /tmp/said"
      "__expect idle: 1"
      # The files: a directory, another name for it, and the trash.
      "echo text > old; files & sleep 2" "__wait 2.5"
      "__sendkey ctrl-n" "__wait 0.5" "made here" "__wait 0.5"
      "__sendkey f2" "__wait 0.5" "__sendkey ctrl-a" "renamed" "__wait 0.5"
      "__sendkey o" "__sendkey delete" "__wait 1" "__sendkey alt-f4" "__wait 1"
      "ls -d renamed made* old .local/share/Trash/files/old >> /tmp/said 2>&1; echo listed >> /tmp/said"
      "__expect .local/share/Trash/files/old" "__expect listed"
      # One file is pulled to a directory, and another to the terminal, which gets its name.
      "say() { echo \"\$@\" >> /tmp/said; }; mkdir -p pull/box; echo x > pull/one; echo y > 'pull/two words'"
      "__sendkey meta_l-right" "__wait 1" "files pull & sleep 2" "__wait 2.5" "__sendkey meta_l-left" "__wait 1"
      "__monitor mouse_move -500 -500" "__monitor mouse_move -500 -500" "__monitor mouse_move -500 -500"
      "__monitor mouse_move 300 169" "__wait 0.5" "__monitor mouse_button 1" "__wait 0.3"
      "__monitor mouse_move 10 -10" "__wait 0.3" "__monitor mouse_move 0 -24" "__wait 0.5"
      "__monitor mouse_button 0" "__wait 1.5" "__monitor mouse_move 0 34" "__wait 0.3"
      # With Escape, nothing happens.
      "__monitor mouse_button 1" "__wait 0.3" "__monitor mouse_move 0 -34" "__wait 0.5" "__sendkey esc"
      "__wait 0.3" "__monitor mouse_button 0" "__wait 0.5" "__monitor mouse_move 0 34" "__wait 0.3"
      "__monitor mouse_button 1" "__wait 0.3" "__monitor mouse_move 100 50" "__wait 0.3"
      "__monitor mouse_move 350 50" "__wait 0.5" "__monitor mouse_button 0" "__wait 0.5" "__click 1 1" "__wait 0.5"
      "__sendkey ctrl-a" "say dropped: " "__expect dropped: /home/alice/pull/two words"
      "say moved: \$(ls pull/box)" "__expect moved: one"
      "__sendkey meta_l" "__wait 1" "__text log out" "__sendkey ret" "__prompt"
      'echo "the desktop ended with $?"' "__prompt"
      "grep -c hidden /tmp/said; grep -cx secret /tmp/said; grep -c renamed /tmp/said" "__prompt"
      "ps | grep -cE '[p]anel|[l]auncher|[t]erminal'" "__prompt"
    )
    EXPECTS=("^the desktop ended with 0$" "^0$" "^1$")
    ;;
  links)
    # Links have a window with a code for phones, or a browser for Linux if there is one. Files have
    # a program. The first browser here is a program of Ristux in a system of its own, and the last one
    # is Firefox.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-240}"
    COMMANDS=(
      # Without a desktop, the terminal shows the link, but only if somebody can see it.
      "xdg-open https://example.org/there" "__prompt"
      "xdg-open https://example.org | cat; echo \"no desktop: \${PIPESTATUS[0]}\"" "__prompt"
      "xdg-open \$'https://a/\\e[2J'; echo \"control: \$?\"" "__prompt"
      "cd /var/lib/linux; rm default; mv alpine .alpine; cd"
      "new=/var/lib/linux/.new; mkdir -p \$new/{bin,dev,etc,home,proc,run,tmp,usr/share/applications}"
      "cp /bin/xdg-open \$new/bin/browse; cp -r /usr/share/fonts \$new/usr/share"
      "printf '[Desktop Entry]\\nName=Browse\\nExec=browse --window %%u\\nMimeType=x-scheme-handler/https;\\n' > \$new/usr/share/applications/web.desktop"
      "chmod 777 /var/lib/linux; chown -R alice \$new"
      "touch /tmp/said; chmod 666 /tmp/said; tail -f /tmp/said &"
      "seat -f alice" "__wait 4" "__sendkey ctrl-alt-t" "__wait 2"
      "say() { echo \"\$@\" >> /tmp/said; }"
      "links() { say \"\$1: \$(pgrep -cf xdg-open.--window) \$(pgrep -cx editor)\"; }"
      "xdg-open 'https://example.org/device?a=b'; sleep 1; links link" "__expect link: 1 0"
      "__sendkey esc" "__wait 0.5" "links closed" "__expect closed: 0 0"
      # With a browser, it is the one that opens a link, in its sandbox.
      "mv /var/lib/linux/.new /var/lib/linux/test; ln -s test /var/lib/linux/default"
      "browsers() { say \"\$1: \$(pgrep -cx browse) \$(pgrep -cf xdg-open.--window)\"; }"
      "xdg-open 'https://example.org/page'; sleep 2; browsers browser" "__expect browser: 1 0"
      "__sendkey esc" "__wait 0.5" "browsers ended" "__expect ended: 0 0"
      "xdg-open none.png; say status \$?" "__expect status 2"
      "echo text > note.txt; xdg-open note.txt; sleep 1; links file" "__expect file: 0 1"
      "__sendkey alt-f4" "__wait 0.5"
      "cd /var/lib/linux; mv test .test; mv .alpine alpine; ln -sfn alpine default; cd"
      "xdg-open https://example.org; n=0; until pgrep -x firefox-esr || [ \$n = 40 ]; do sleep 1; n=\$((n + 1)); done > /dev/null"
      "say firefox: \$(pgrep -cx firefox-esr) \$(pgrep -cf xdg-open.--window)" "__expect firefox: 1 0"
      "__sendkey ctrl-alt-backspace" "__prompt"
    )
    EXPECTS=("^https://example.org/there$" "^no desktop: 3$" "^control: 1$")
    ;;
  portal)
    # What programs for Linux ask of the desktop. Firefox lets somebody choose a file.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-240}"
    COMMANDS=(
      "seat -f alice /bin/desktop /bin/portal_check" "__expect portal: click"
      "__monitor mouse_move 9 9" "__wait 0.5" "__monitor mouse_button 1" "__wait 0.3" "__monitor mouse_button 0"
      "__wait 3" "__sendkey end" "__wait 0.5" "__sendkey ret"
      # The desktop ends with the program.
      "__expect portal: got: " "__prompt"
    )
    EXPECTS=(
      "^portal: dark: (<uint32 1>,)$"
      "^portal: version: (<uint32 3>,)$"
      "^portal: refused: NotAllowed$"
      "^portal: unknown: UnknownMethod$"
      "^portal: message: (uint32 1,)$"
      "^portal: asked: 1$"
      "^portal: left: 0$"
      "^portal: hidden: 1$"
      "^portal: got: in the file$"
    )
    ;;
  get-firefox)
    # For scripts/build_firefox.sh, which has an image without Firefox and a second, empty disk.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-900}"
    COMMANDS=(
      "__expect this computer is 10.0.2.15" "linux add alpine" "__prompt"
      "linux install firefox-esr" "__prompt"
      "rm -f /var/lib/linux/alpine/var/cache/apk/*"
      "sed -i '/^alice:/d' /var/lib/linux/alpine/etc/passwd /var/lib/linux/alpine/etc/group"
      ": > /var/lib/linux/alpine/etc/machine-id"
      "test -x /var/lib/linux/alpine/usr/bin/firefox-esr && tar -cf /dev/vdb -C /var/lib/linux alpine && sync && echo 'written: yes'"
      "__prompt"
    )
    EXPECTS=("^written: yes$")
    ;;
  shutdown-timer)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    COMMANDS=("shutdown -k -t 1")
    EXPECTS=(
      "^shutdown: scheduled poweroff in 1 second$"
      "^shutdown: 1 second remaining$"
      "^shutdown: dry run complete; kernel reboot syscall skipped$"
    )
    ;;
  poweroff-delay)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.2}"
    COMMANDS=("poweroff -t 1")
    EXPECTS=(
      "^shutdown: scheduled poweroff in 1 second$"
      "^shutdown: 1 second remaining$"
      "^powering off$"
      "Powering off\\."
    )
    ;;
  job-control)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-0.6}"
    COMMANDS=(
      "sleep 60 &"
      "jobs"
      "fg"
      "__sendkey ctrl-c"
      "echo after ctrlc"
      "sleep 60"
      "__sendkey ctrl-z"
      "jobs"
      "bg"
      "fg"
      "__sendkey ctrl-c"
      "echo after ctrlz"
    )
    EXPECTS=(
      "\\[1\\]+  Running  *sleep 60 &"
      "TTY delivered signal 2 to foreground pgrp"
      "^after ctrlc$"
      "TTY delivered signal 20 to foreground pgrp"
      "\\[1\\]+  Stopped  *sleep 60"
      "\\[1\\]+ sleep 60 &"
      "^after ctrlz$"
    )
    ;;
  pkg)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "pkg list"
      "pkg info cargo"
      "pkg files findutils"
      "pkg deps rust-std-libs"
      "pkg owner /bin/tar /bin/ls /usr/bin/none /etc/motd"
      "pkg info none; echo status-\$?"
      "pkg verify"
      "__expect yawl: "
      "echo more >> /usr/share/misc/pci.ids; rm /bin/rg; chmod 700 /bin/fd"
      "pkg verify ripgrep fd pci-ids findutils; echo status-\$?"
      "pkg versions"
      "pkg remove fd; pkg upgrade; pkg rollback"
      "ls -l /bin | cat"
    )
    EXPECTS=(
      "^tzdata 20[0-9]*[a-z]$"
      "^name: cargo$"
      "^version: $RUST_VERSION_RE$"
      "^needs: rustc rust-std-libs$"
      "^/bin/xargs$"
      "^ristux-ld$"
      "^ristux$"
      "^coreutils$"
      "^pkg: /usr/bin/none belongs to no package$"
      "^base-files$"
      "^pkg: none is not installed$"
      "^python: all [0-9]* files are right$"
      "^ristux: all [0-9]* files are right$"
      "^/usr/share/misc/pci.ids: has changed$"
      "^/bin/rg: is missing$"
      "^/bin/fd: has changed$"
      "^findutils: all 2 files are right$"
      "^status-1$"
      "^[0-9.]*  runs now$"
      "^pkg: fd belongs to the system and cannot be removed$"
      "^pkg: no server is set; add"
      "^pkg: there is no older version here$"
      " /bin -> system/current/bin$"
    )
    ;;
  ar)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    COMMANDS=(
      "mkdir /tmp/archeck"
      "cd /tmp/archeck"
      "echo objone > foo.o"
      "echo objtwo > bar.o"
      "ar rcs libtiny.a foo.o bar.o"
      "ar t libtiny.a"
      "rm foo.o"
      "rm bar.o"
      "ar x libtiny.a"
      "cat foo.o"
      "cat bar.o"
      "echo more > a_rather_long_name_of_an_object.o"
      "ar r libtiny.a a_rather_long_name_of_an_object.o && ranlib libtiny.a"
      "ar t libtiny.a | wc -l"
      "ar p libtiny.a a_rather_long_name_of_an_object.o"
      # A damaged archive is left alone.
      "head -c 100 libtiny.a > broken.a; ar r broken.a foo.o; wc -c < broken.a"
    )
    EXPECTS=(
      "^foo.o$"
      "^bar.o$"
      "^objone$"
      "^objtwo$"
      "^3$"
      "^more$"
      "^ar: broken.a: file format not recognized$"
      "^100$"
    )
    ;;
  pkgconf)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    COMMANDS=(
      "pkgconf --version"
      "pkgconf --exists ristux"
      "pkgconf --modversion ristux"
      "pkgconf --print-requires ristux"
      "pkgconf --cflags ristux"
      "pkgconf --libs ristux"
    )
    EXPECTS=(
      "^pkgconf 0.1.0$"
      "^0.1.0$"
    )
    ;;
  make)
    # Most checks are in the list `make.txt` of the scenario `commands`.
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "mkdir /tmp/makecheck"
      "cd /tmp/makecheck"
      "printf '.PHONY: all\nNAME = ristux\nall: stamp\n' > Makefile"
      "printf 'stamp:\n\techo built-\$(NAME) > \$@\n\techo target-\$@ >> \$@\n' >> Makefile"
      "make -s"
      "cat stamp"
      "make NAME=other -B -j4 && cat stamp"
    )
    EXPECTS=(
      "^built-ristux$"
      "^target-stamp$"
      "^built-other$"
    )
    ;;
  toolchain)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-1200}"
    COMMANDS=(
      "rustc --version"
      "__prompt"
      "__expect rustc $RUST_VERSION ("
      # One run prints all three; the last target in the list marks its end.
      "rustc --print sysroot --print target-libdir --print target-list"
      "__prompt"
      "__expect xtensa-esp32s3-none-elf"
      "grep linker /usr/lib/rustlib/x86_64-unknown-ristux/target.json"
      "__prompt"
      "grep family /usr/lib/rustlib/x86_64-unknown-ristux/target.json"
      "__prompt"
      "cargo --version"
      "__prompt"
      "__expect cargo $RUST_VERSION ("
      "rustdoc --version"
      "__prompt"
      "ristux-ld --version"
      "__prompt"
      "ristux-ld --self-test"
      "__prompt"
      "ristux-ld --self-test-archive"
      "__prompt"
      "toolchain_check files"
      "__prompt"
      "__expect toolchain.sh: "
      "pkg verify rustc cargo ristux-ld rust-std-libs rust-ristux-overlays"
      "__prompt"
      "__expect rust-ristux-overlays: all "
      "pkg files rust-std-libs"
      "__prompt"
    )
    EXPECTS=(
      "^rustc $RUST_VERSION_RE"
      "^x86_64-unknown-ristux$"
      "^/usr$"
      "^/usr/lib/rustlib/x86_64-unknown-ristux/lib$"
      "^  \"linker\": \"ristux-ld\",$"
      "^  \"target-family\": \"unix\",$"
      "^cargo $RUST_VERSION_RE "
      "^rustdoc $RUST_VERSION_RE ("
      "^ristux-ld 0\\.3\\.0-bootstrap$"
      "^ristux-ld: self-test linked static ELF64 ET_EXEC$"
      "^ristux-ld: self-test linked archive/rlib input$"
      "^toolchain.sh: [0-9]* passed, 0 failed$"
      "^rustc: all [0-9]* files are right$"
      "^cargo: all [0-9]* files are right$"
      "^ristux-ld: all [0-9]* files are right$"
      "^rust-std-libs: all [0-9]* files are right$"
      "^rust-ristux-overlays: all [0-9]* files are right$"
      "^/usr/lib/rustlib/x86_64-unknown-ristux/lib/libcore-.*\\.rlib$"
      "^/usr/lib/rustlib/x86_64-unknown-ristux/lib/libstd-.*\\.rlib$"
    )
    ;;
  cargo-local)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-2200}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-1900}"
    COMMANDS=(
      'cargo new /tmp/cargo-local'
      '__expect Creating binary (application) `cargo-local` package'
      '__wait 5'
      "grep 'edition = \"2024\"' /tmp/cargo-local/Cargo.toml"
      'cargo run --manifest-path /tmp/cargo-local/Cargo.toml'
      '__expect Hello, world!'
      'echo cargo-local-ok'
    )
    EXPECTS=(
      '^    Creating binary (application) `cargo-local` package$'
      '^edition = "2024"$'
      '^   Compiling cargo-local v0\.1\.0 (/tmp/cargo-local)$'
      '^    Finished `dev` profile .* target(s) in .*$'
      '^     Running `/*tmp/cargo-local/target/debug/cargo-local`$'
      '^Hello, world!$'
      '^cargo-local-ok$'
    )
    ;;
  rust-native-std)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-2200}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-1900}"
    COMMANDS=(
      "toolchain_check hosted"
      "__expect toolchain.sh: "
    )
    EXPECTS=(
      "^toolchain.sh: [0-9]* passed, 0 failed$"
    )
    ;;
  rust-thread-codegen)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-2200}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-1900}"
    COMMANDS=(
      "toolchain_check threads"
      "__expect toolchain.sh: "
    )
    EXPECTS=(
      "^toolchain.sh: [0-9]* passed, 0 failed$"
    )
    ;;
  cargo-std)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-2200}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-1900}"
    COMMANDS=(
      'cargo new /tmp/cargo-std'
      '__expect Creating binary (application) `cargo-std` package'
      '__wait 5'
      'cargo run --manifest-path /tmp/cargo-std/Cargo.toml'
      '__expect Hello, world!'
    )
    EXPECTS=(
      '^    Creating binary (application) `cargo-std` package$'
      '^   Compiling cargo-std v0\.1\.0 (/tmp/cargo-std)$'
      '^    Finished `dev` profile .* target(s) in .*$'
      '^     Running `/*tmp/cargo-std/target/debug/cargo-std`$'
      '^Hello, world!$'
    )
    ;;
  cargo-path)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-4000}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-3600}"
    COMMANDS=(
      'cargo new --lib /tmp/path-lib'
      '__expect Creating library `path-lib` package'
      '__wait 5'
      'cargo new /tmp/path-app'
      '__expect Creating binary (application) `path-app` package'
      '__wait 5'
      "echo 'path-lib = { path = \"../path-lib\" }' >> /tmp/path-app/Cargo.toml"
      'cargo run --manifest-path /tmp/path-app/Cargo.toml'
      '__expect Hello, world!'
      'echo cargo-path-ok'
    )
    EXPECTS=(
      '^    Creating library `path-lib` package$'
      '^    Creating binary (application) `path-app` package$'
      '^   Compiling path-lib v0\.1\.0 (/tmp/path-lib)$'
      '^   Compiling path-app v0\.1\.0 (/tmp/path-app)$'
      '^    Finished `dev` profile .* target(s) in .*$'
      '^     Running `/*tmp/path-app/target/debug/path-app`$'
      '^Hello, world!$'
      '^cargo-path-ok$'
    )
    ;;
  cargo-tests)
    # `cargo test`, `cargo doc`, and programs that go on after a panic.
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-1200}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-1000}"
    COMMANDS=("cargo_tests" "__expect  passed, " "__prompt")
    EXPECTS=("^cargo_tests.sh: [0-9]* passed, 0 failed$")
    ;;
  cargo-workspace)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    TIMEOUT_SECONDS="${RISTUX_QUICK_TIMEOUT:-4000}"
    EXPECT_TIMEOUT="${RISTUX_QUICK_EXPECT_TIMEOUT:-3600}"
    COMMANDS=(
      'mkdir -p /tmp/cargo-workspace'
      'cargo new --lib /tmp/cargo-workspace/shared'
      '__expect Creating library `shared` package'
      '__wait 5'
      'cargo new /tmp/cargo-workspace/app'
      '__expect Creating binary (application) `app` package'
      '__wait 5'
      "echo '[workspace]' > /tmp/cargo-workspace/Cargo.toml"
      "echo 'resolver = \"3\"' >> /tmp/cargo-workspace/Cargo.toml"
      "echo 'members = [\"shared\", \"app\"]' >> /tmp/cargo-workspace/Cargo.toml"
      'cargo build --workspace --manifest-path /tmp/cargo-workspace/Cargo.toml'
      '__expect Finished `dev` profile'
      '__wait 5'
      '/tmp/cargo-workspace/target/debug/app'
      '__expect Hello, world!'
      'echo cargo-workspace-ok'
    )
    EXPECTS=(
      '^    Creating library `shared` package$'
      '^    Creating binary (application) `app` package$'
      '^   Compiling shared v0\.1\.0 (/tmp/cargo-workspace/shared)$'
      '^   Compiling app v0\.1\.0 (/tmp/cargo-workspace/app)$'
      '^    Finished `dev` profile .* target(s) in .*$'
      '^Hello, world!$'
      '^cargo-workspace-ok$'
    )
    ;;
  rust-std)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-2}"
    COMMANDS=(
      "std_check"
      "__expect std_check: "
      "__prompt"
      "rust_std_probe"
    )
    EXPECTS=(
      "^std_check: [0-9]* passed, 0 failed$"
      "^hello from Ristux std thread 42$"
    )
    ;;
  sysinfo)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "uptime"
      "cat /proc/loadavg"
      "ulimit -n"
      "sh -c 'ulimit -f 4; cat /bin/sh > /tmp/limited; echo status \$?; wc -c /tmp/limited'"
      "sh -c 'ulimit -St 1; yes > /dev/null'; echo status \$?"
      "sh -c 'ulimit -n 50; ulimit -Hn; ulimit -n 60'"
      "free"
      "cat /proc/uptime"
      "cat /proc/meminfo"
    )
    EXPECTS=(
      "^ [0-9:]* up [0-9][0-9]* min,  1 user,  load average: [0-9]*\\.[0-9][0-9], [0-9]*\\.[0-9][0-9], [0-9]*\\.[0-9][0-9]$"
      "^[0-9]*\\.[0-9][0-9] [0-9]*\\.[0-9][0-9] [0-9]*\\.[0-9][0-9] [0-9]*/[0-9]* [0-9]*$"
      "^1024$"
      "^2048 /tmp/limited$"
      "^status 153$"
      "^status 152$"
      "^50$"
      "^               total        used        free      shared  buff/cache   available$"
      "^Mem:   "
      "^Swap:  *0  *0  *0$"
      "^[0-9][0-9]*\\.[0-9][0-9] [0-9][0-9]*\\.[0-9][0-9]$"
      "^MemTotal:"
      "^MemFree:"
      "^MemAvailable:"
      "^HeapUsed:"
      "^HeapFree:"
    )
    ;;
  ps)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "ps"
      "ps aux"
      "ps -ef | head -3"
      "ls /proc | cat"
      "cat /proc/self/status"
      "sleep 100 & sleep 1; pgrep -a sleep; pkill -e sleep"
    )
    EXPECTS=(
      "^    PID TTY          TIME CMD$"
      "^ *[0-9]* console  00:00:00 ps$"
      "^USER         PID %CPU %MEM    VSZ   RSS TTY      STAT START   TIME COMMAND$"
      "^root *[0-9]* .* console  R+ *[0-9:]*   0:00 ps aux$"
      "^UID          PID    PPID  C STIME TTY          TIME CMD$"
      "^root           1       0  0 [0-9:]* .* 00:00:0[0-9] /bin/init$"
      "^self$"
      "^Pid:.[0-9][0-9]*$"
      "^Name:.cat$"
      "^State:.R (running)$"
      "^[0-9]* sleep 100$"
      "^sleep killed (pid [0-9]*)$"
    )
    ;;
  df)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "df"
      "df /"
    )
    EXPECTS=(
      "^Filesystem  *1K-blocks  *Used  *Available Use% Mounted on$"
      "^/dev/vda[ ][ ]*[0-9][0-9]*[ ][ ]*[0-9][0-9]*[ ][ ]*[0-9][0-9]*[ ][ ]*[0-9][0-9]*% /$"
      "^tmpfs .* /tmp$"
    )
    ;;
  sourcepkg)
    COMMAND_WAIT="${RISTUX_QUICK_COMMAND_WAIT:-1}"
    COMMANDS=(
      "mkdir /tmp/sourcepkg"
      "cd /tmp/sourcepkg"
      "gzip -dc /usr/share/testdata/ristuxpkg-0.1.tar.gz | tar -xf -"
      "patch -p1 -i /usr/share/testdata/ristuxpkg.patch"
      "cd ristuxpkg-0.1"
      "make -s"
      "cat build/output.txt"
      "make -s install"
      "cat /tmp/pkgroot/share/ristuxpkg/output.txt"
    )
    EXPECTS=(
      "^patching file ristuxpkg-0.1/src/message\\.txt$"
      "^source package payload$"
      "^patched by ristux patch$"
      "^built-from-source$"
    )
    ;;
  command)
    shift
    if [[ $# -eq 0 ]]; then
      echo "usage: scripts/quick_fixture.sh command <shell command> [expect...]" >&2
      exit 2
    fi
    COMMANDS=("$1")
    shift
    if [[ $# -eq 0 ]]; then
      EXPECTS=("TTY canonical line ready: ${COMMANDS[0]}")
    else
      EXPECTS=("$@")
    fi
    ;;
  *)
    echo "unknown scenario '$SCENARIO' (try boot, toolchain, rust-std, make, pkgconf, or command)" >&2
    exit 2
    ;;
esac

send_text() {
  local text="$1"
  local i ch lower keys
  for ((i = 0; i < ${#text}; i++)); do
    ch="${text:i:1}"
    case "$ch" in
      [a-z0-9]) keys="$ch" ;;
      ' ') keys='spc' ;;
      '|') keys='alt-1' ;;
      '&') keys='shift-6' ;;
      '$') keys='shift-4' ;;
      '%') keys='shift-5' ;;
      '*') keys='shift-bracket_right' ;;
      '(') keys='shift-8' ;;
      ')') keys='shift-9' ;;
      '[') keys='alt-8' ;;
      ']') keys='alt-9' ;;
      '{') keys='alt-7' ;;
      '}') keys='alt-0' ;;
      '/') keys='shift-7' ;;
      \\) keys='alt-shift-7' ;;
      '?') keys='shift-minus' ;;
      ';') keys='shift-comma' ;;
      ':') keys='shift-dot' ;;
      "'") keys='minus' ;;
      '"') keys='shift-2' ;;
      '`') keys='bracket_left spc' ;;
      '^') keys='shift-bracket_left spc' ;;
      '#') keys='alt-3' ;;
      '!') keys='shift-1' ;;
      '.') keys='dot' ;;
      ',') keys='comma' ;;
      '-') keys='slash' ;;
      '_') keys='shift-slash' ;;
      '=') keys='shift-0' ;;
      '+') keys='bracket_right' ;;
      '@') keys='alt-2' ;;
      '>') keys='shift-less' ;;
      '<') keys='less' ;;
      '~') keys='alt-n' ;;
      A|B|C|D|E|F|G|H|I|J|K|L|M|N|O|P|Q|R|S|T|U|V|W|X|Y|Z)
        lower="$(printf '%s' "$ch" | tr 'A-Z' 'a-z')"
        keys="shift-$lower"
        ;;
      *) echo "quick_fixture: unsupported key '$ch'" >&2; return 1 ;;
    esac
    for keys in $keys; do
      send_key "$keys"
    done
  done
  finish_keys
}

# QEMU types by itself, one key after the other. Its keyboards keep 16 events until the system takes
# them, and forget what is more. So this never sends more than that before the log has them all.
# Only keys that were let go count there, because a desktop keeps the others for itself.
KEYS_WAITING=0
KEYS_LOGGED=0
count_logged_keys() {
  grep -acE "keyboard scancode 0x([89a-d]|e[2-9a-f]|f)" "$CURRENT_LOG" 2>/dev/null || true
}
send_key() {
  # Each key that is held, and each that is let go.
  local parts="${1//[^-]/}"
  local events=$((2 * (${#parts} + 1)))
  (( KEYS_WAITING + events <= 16 )) || finish_keys
  (( KEYS_WAITING > 0 )) || KEYS_LOGGED="$(count_logged_keys)"
  printf 'sendkey %s %s\n' "$1" "$KEY_HOLD"
  KEYS_WAITING=$((KEYS_WAITING + events))
}

# Waits until the system has everything that was typed, or for a second when some of it is missing.
finish_keys() {
  local millis=$((KEYS_WAITING * KEY_HOLD)) wanted=$((KEYS_LOGGED + KEYS_WAITING / 2)) tries=50
  (( KEYS_WAITING > 0 )) || return 0
  KEYS_WAITING=0
  sleep "$((millis / 1000)).$(printf '%03d' $((millis % 1000)))"
  while (( $(count_logged_keys) < wanted )); do
    if (( tries-- == 0 )); then
      echo "quick_fixture: keys are missing in the log" >&2
      return
    fi
    sleep 0.02
  done
}

# Whether a log contains a panic that nobody expects.
panicked_in() {
  grep "kernel panic" "$1" 2>/dev/null | grep -Eqv "${PANIC:-^$}"
}

# Follows the log for some seconds until there is a text, which is not a pattern, or a prompt of the
# shell that came after MARK. Returns 1 when nothing can come anymore, and 2 when it took too long.
follow_log() {
  perl -MTime::HiRes=time,sleep -e '
    my ($log, $expected_panic, $mark, $needs_line, $seconds, $kind, $wanted) = @ARGV;
    my ($start, $changed, $last_size) = (time, time, -1);
    # Key releases, and news about devices, can be logged after the prompt. So can the last words of programs
    # whose desktop has ended.
    my $noise = qr/(?:keyboard scancode|Network:|USB |Disk |Io error: Broken pipe).*\n/;
    while (1) {
      my $waited = time - $start;
      my $size = -s $log // 0;
      # What was typed can be missing in the log. A prompt that stays is good then, too.
      my $is_late = $kind eq "prompt" && $waited > 10;
      if ($size != $last_size || $is_late) {
        $changed = time if $size != $last_size;
        $last_size = $size;
        my $text = "";
        if (open my $file, "<:raw", $log) { local $/; $text = <$file> // ""; }
        if ($kind eq "text") {
          (my $plain = $text) =~ s/\e\[[0-9;]*[mK]//g;
          exit 0 if index($plain, $wanted) >= 0;
        } else {
          my $answer = $mark < length $text ? substr($text, $mark) : "";
          $answer =~ s/$noise//g;
          # A program in the background can end its line after the prompt.
          exit 0 if $answer =~ /[\$#] \n*\z/ && (!$needs_line || $answer =~ /\n.*[\$#] \n*\z/);
          if ($is_late) {
            $answer = substr($text, -400);
            $answer =~ s/$noise//g;
            if ($answer =~ /[\$#] \n*\z/) {
              print STDERR "quick_fixture: took an old prompt\n";
              exit 0;
            }
          }
        }
        for my $line ($text =~ /^.*kernel panic.*$/mg) {
          next if $expected_panic ne "" && $line =~ /$expected_panic/;
          print STDERR "quick_fixture: kernel panic in $log\n";
          exit 1;
        }
      }
      exit 1 if -e "$log.late";
      exit 0 if $kind eq "prompt" && $wanted && time - $changed > $wanted;
      exit 2 if $waited >= $seconds;
      sleep 0.02;
    }
  ' "$CURRENT_LOG" "$PANIC" "$MARK" "$NEEDS_LINE" "$1" "$2" "${3:-}"
}

# Says what did not come, and keeps a picture of the screen.
show_timeout() {
  local picture="${CURRENT_LOG%.*}.png"
  printf 'screendump %s -f png\n' "$picture"
  sleep 1
  echo "quick_fixture: timed out waiting for $1; see $picture" >&2
}

# Waits for a text, which is not a pattern.
wait_for_serial() {
  local status=0
  follow_log "${2:-$EXPECT_TIMEOUT}" text "$1" || status=$?
  (( status != 2 )) || show_timeout "serial text: $1"
  return "$status"
}

# Waits for the shell to print a new prompt. Typing earlier loses keys: the guest
# does not read the keyboard during long system calls, and its buffer is small.
wait_for_prompt() {
  local status=0
  follow_log "$EXPECT_TIMEOUT" prompt || status=$?
  (( status != 2 )) || show_timeout "the shell prompt"
  return "$status"
}

# Only a prompt that comes from now on is an answer. The echo of what is typed can look like
# one, too, so after a whole line there also has to be the end of that.
MARK=0
NEEDS_LINE=0
set_mark() {
  NEEDS_LINE="$1"
  MARK=$(($(wc -c < "$CURRENT_LOG" 2>/dev/null || echo 0)))
}

# Gives what was typed the time that it needs, before the next step.
settle() {
  local next="$1" longest="$2" quiet="${3:-0}"
  case "$next" in
    "__prompt" | "__expect "*) return ;;
    # This says how long it takes.
    "__wait "*) longest="$(awk -v a="$longest" 'BEGIN { print (a < 0.2 ? a : 0.2) }')" ;;
  esac
  local status=0
  follow_log "$longest" prompt "$quiet" || status=$?
  (( status != 1 ))
}

# Does one step. The one after it says whether this one has to wait.
send_command() {
  local command="$1" next="${2:-}" quiet=0
  case "$command" in
    "__prompt")
      wait_for_prompt
      return
      ;;
    "__text "*)
      quiet="$KEYS_QUIET"
      set_mark 0
      send_text "${command#__text }" || return 1
      ;;
    "__sendkey "*)
      quiet="$KEYS_QUIET"
      set_mark 0
      send_key "${command#__sendkey }"
      finish_keys
      ;;
    "__wait "*)
      sleep "${command#__wait }"
      return
      ;;
    "__click "*)
      # A button of the mouse, and how often. The mouse only tells what is held now and then.
      local button count
      read -r _ button count <<< "$command"
      while (( count-- > 0 )); do
        printf 'mouse_button %s\n' "$button"
        sleep 0.05
        printf 'mouse_button 0\n'
        sleep 0.05
      done
      return
      ;;
    "__monitor "*)
      printf '%s\n' "${command#__monitor }"
      # It is done at once, but the system needs a moment to notice.
      sleep "$(awk -v a="$COMMAND_WAIT" 'BEGIN { print (a < 0.3 ? a : 0.3) }')"
      return
      ;;
    "__position "*)
      # The monitor can only move a pointer, and not put it somewhere.
      python3 -I - "$QMP_SOCKET" ${command#__position } >&2 <<'EOF' || return 1
import json, socket, sys

connection = socket.socket(socket.AF_UNIX)
connection.settimeout(5)
connection.connect(sys.argv[1])
answers = connection.makefile()
answers.readline()
events = [
    {"type": "abs", "data": {"axis": axis, "value": int(value)}}
    for axis, value in zip("xy", sys.argv[2:])
]
for request in (
    {"execute": "qmp_capabilities"},
    {"execute": "input-send-event", "arguments": {"events": events}},
):
    connection.sendall(json.dumps(request).encode())
    answer = json.loads(answers.readline())
    if "return" not in answer:
        sys.exit(f"QEMU refuses: {answer}")
EOF
      ;;
    "__expect "*)
      wait_for_serial "${command#__expect }"
      return
      ;;
    *)
      set_mark 1
      send_text "$command" || return 1
      send_key ret
      finish_keys
      ;;
  esac
  settle "$next" "$COMMAND_WAIT" "$quiet"
}

log_in() {
  wait_for_serial "login: " "$BOOT_TIMEOUT" || return 1
  send_command "root" "__prompt" && wait_for_prompt || return 1
  # What needs a network needs an address first, which can come after the prompt.
  [[ -z "${QEMU_NETWORK:-}" ]] || wait_for_serial "this computer is 10.0.2.15 on eth0" 60
}

send_commands() {
  log_in || return 1
  while (( $# > 0 )); do
    send_command "$1" "${2:-}" || return 1
    shift
  done
}

# Starts the system, logs in as root, types the commands, and turns the machine off.
run_machine() {
  CURRENT_LOG="$1"
  shift
  local failed="$CURRENT_LOG.failed"
  rm -f "$CURRENT_LOG" "$failed" "$CURRENT_LOG.late"
  (
    if ! send_commands "$@"; then
      : >"$failed"
      printf 'quit\n'
    elif [[ "$SCENARIO" != poweroff* && "${!#}" != poweroff ]]; then
      printf 'quit\n'
    fi
  ) | "$QEMU_BIN" "${QEMU_ARGS[@]}" -display none -no-reboot \
    -serial "file:$CURRENT_LOG" -monitor stdio >"$CURRENT_LOG.monitor" &
  local qemu_pid=$!
  (
    # `sleep` ends with this, or `make` would wait for it.
    sleep "$TIMEOUT_SECONDS" &
    trap 'kill $!' TERM
    wait $! || exit 0
    if kill -0 "$qemu_pid" 2>/dev/null; then
      echo "quick_fixture: timed out after ${TIMEOUT_SECONDS}s" >&2
      : >"$CURRENT_LOG.late"
      kill "$qemu_pid" 2>/dev/null || true
    fi
  ) &
  local watchdog_pid=$! status=0
  wait "$qemu_pid" || status=$?
  kill "$watchdog_pid" 2>/dev/null || true
  wait "$watchdog_pid" 2>/dev/null || true
  rm -f "$CURRENT_LOG.monitor" "$CURRENT_LOG.late"
  if (( status != 0 )); then
    echo "quick_fixture: qemu exited with $status; see $CURRENT_LOG" >&2
    exit "$status"
  fi
  if [[ -e "$failed" ]]; then
    rm -f "$failed"
    echo "quick_fixture: not everything was typed; see $CURRENT_LOG" >&2
    exit 1
  fi
}

normalize_serial_noise() {
  local log="$1"
  # A progress bar goes back to the start of its line, where other text can follow.
  local tmp="${log}.normalized"
  perl -0pe 's/(keyboard scancode 0x[0-9a-fA-F]+|timer tick [0-9]+)\r?\n//g; s/\e\[[0-9;]*[mK]//g; s/\r(?!\r*\n)/\n/g' "$log" > "$tmp"
  mv "$tmp" "$log"
}

check_log() {
  local log="$1"
  shift
  normalize_serial_noise "$log"
  local pattern
  for pattern in "$@"; do
    if ! grep -q "$pattern" "$log"; then
      echo "quick_fixture: missing '$pattern' in $log" >&2
      exit 1
    fi
  done
  if panicked_in "$log"; then
    echo "quick_fixture: kernel panic found in $log" >&2
    exit 1
  fi
  if grep -Eq "User page fault|userland panic|: (fork|cannot make pipe): " "$log"; then
    echo "quick_fixture: userspace failure found in $log" >&2
    exit 1
  fi
  if [[ -n "$NEVER" ]] && grep -Eq "$NEVER" "$log"; then
    echo "quick_fixture: $(grep -Em 1 "$NEVER" "$log") must not be in $log" >&2
    exit 1
  fi
}

if [[ "$REBUILD" != "0" || ! -f "$ISO_IMAGE" || ! -f "$DISK_IMAGE" ]]; then
  make iso KERNEL_PROFILE=checked ISO_IMAGE="$ISO_IMAGE" DISK_IMAGE="$DISK_IMAGE"
fi

if [[ "$SCENARIO" == damage ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  cp -c "$DISK_IMAGE" "$SCRATCH/copy" 2>/dev/null || cp "$DISK_IMAGE" "$SCRATCH/copy"
  DISK_IMAGE="$SCRATCH/copy"
  scripts/damage_volume.py "$DISK_IMAGE"
fi

# Options for the kernel, for any scenario: a second ISO has them.
if [[ -n "${BOOT_OPTIONS:-}" ]]; then
  OPTIONS_ISO="${SERIAL_LOG%.*}-options.iso"
  rm -f "$OPTIONS_ISO"
  sed "s|\(multiboot2 .*\)|\1 $BOOT_OPTIONS|" iso/boot/grub/grub.cfg > "$OPTIONS_ISO.cfg"
  xorriso -indev "$ISO_IMAGE" -outdev "$OPTIONS_ISO" -boot_image any replay \
    -map "$OPTIONS_ISO.cfg" /boot/grub/grub.cfg > "$OPTIONS_ISO.log" 2>&1
  rm -f "$OPTIONS_ISO.cfg" "$OPTIONS_ISO.log"
  ISO_IMAGE="$OPTIONS_ISO"
fi

QEMU_ARGS=(-cdrom "$ISO_IMAGE")
QEMU_ARGS+=($QEMU_FLAGS)
if [[ -n "${DISK_LOG:-}" ]]; then
  # All that is written to the disk goes to this file, too, in the order of the writes.
  : >"$DISK_LOG"
  QEMU_ARGS+=(
    -blockdev "driver=file,filename=$DISK_IMAGE,node-name=image"
    -blockdev "driver=file,filename=$DISK_LOG,node-name=log"
    -blockdev "driver=blklogwrites,file=image,log=log,node-name=hd0"
    -device "virtio-blk-pci,drive=hd0,write-cache=on"
  )
else
  QEMU_ARGS+=(
    -drive "file=$DISK_IMAGE,if=none,id=hd0,format=raw"
    -device "virtio-blk-pci,drive=hd0"
  )
fi
if [[ -n "${RISTUX_ARCHIVE_DISK:-}" ]]; then
  QEMU_ARGS+=(
    -drive "file=$RISTUX_ARCHIVE_DISK,if=none,id=archive,format=raw"
    -device "virtio-blk-pci,drive=archive"
  )
fi
if [[ -n "${QEMU_NETWORK:-}" ]]; then
  QEMU_ARGS+=(-netdev "$QEMU_NETWORK" -device "virtio-net-pci,netdev=net0")
fi

if [[ "$SCENARIO" == cards ]]; then
  QEMU_ARGS+=(-nic none -boot d)
  number=2
  for model in e1000 e1000e igb virtio-net-pci; do
    network="user,id=card$number,net=10.0.$number.0/24"
    QEMU_ARGS+=(
      -netdev "$network,guestfwd=tcp:10.0.$number.100:7-cmd:cat"
      -device "$model,netdev=card$number"
    )
    number=$((number + 1))
  done
fi

if [[ "$SCENARIO" == usb ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  QMP_SOCKET="$SCRATCH/qmp"
  QEMU_ARGS+=(
    -boot d
    -qmp "unix:$QMP_SOCKET,server=on,wait=off"
    -device "qemu-xhci,id=usb"
    -device "usb-hub,bus=usb.0,port=1,id=hub"
    -device "usb-mouse,bus=usb.0,port=1.1"
    -device "usb-kbd,bus=usb.0,port=1.2"
    -device "usb-tablet,bus=usb.0,port=2,id=tablet"
  )
fi

if [[ "$SCENARIO" == adapter ]]; then
  QEMU_ARGS+=(
    -netdev "user,id=card,guestfwd=tcp:10.0.2.100:7-cmd:cat"
    -device "qemu-xhci,id=usb"
    -device "usb-hub,bus=usb.0,port=1"
    -device "usb-net,bus=usb.0,port=1.1,netdev=card,id=adapter"
  )
fi

if [[ "$SCENARIO" == music || "$SCENARIO" == hdmi ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  QEMU_ARGS+=(
    -audiodev "wav,id=music,path=$SCRATCH/music.wav"
    -device intel-hda -device "hda-output,audiodev=music"
  )
fi

if [[ "$SCENARIO" == sound ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  QEMU_ARGS+=(
    -audiodev "wav,id=usb,path=$SCRATCH/usb.wav"
    -audiodev "wav,id=hda,path=$SCRATCH/hda.wav"
    -audiodev "none,id=none"
    -device "qemu-xhci,id=usb"
    -device "usb-audio,bus=usb.0,audiodev=usb,id=speaker"
    -device "intel-hda,id=first"
    -device "hda-duplex,bus=first.0,audiodev=none"
    -device "ich9-intel-hda,id=second"
    -device "hda-output,bus=second.0,audiodev=hda"
  )
fi

if [[ "$SCENARIO" == sticks ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  cp -c "$DISK_IMAGE" "$SCRATCH/copy" 2>/dev/null || cp "$DISK_IMAGE" "$SCRATCH/copy"
  for disk in copy second third fourth cd; do
    [[ $disk == copy ]] || dd if=/dev/zero of="$SCRATCH/$disk" bs=1048576 count=0 seek=64 2>/dev/null
    QEMU_ARGS+=(-blockdev "driver=raw,node-name=$disk,file.driver=file,file.filename=$SCRATCH/$disk")
  done
  QEMU_ARGS+=(
    -boot d
    -object "throttle-group,id=group,x-bps-write=8000000"
    -blockdev "driver=throttle,node-name=slow,throttle-group=group,file=second"
    -device "qemu-xhci,id=usb"
    -device "usb-storage,bus=usb.0,port=1,id=copy,drive=copy"
    -device "usb-hub,bus=usb.0,port=2"
    -device "usb-storage,bus=usb.0,port=2.2,id=second,drive=slow"
    -device "usb-bot,bus=usb.0,port=3,id=reader"
    -device "scsi-hd,bus=reader.0,lun=0,drive=third"
    -device "scsi-hd,bus=reader.0,lun=1,drive=fourth"
    -device "scsi-cd,bus=reader.0,lun=2,drive=cd"
  )
fi

if [[ "$SCENARIO" == automount ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  QEMU_ARGS+=(-boot d -device "qemu-xhci,id=usb")
  number=0
  for disk in one two; do
    number=$((number + 1))
    dd if=/dev/zero of="$SCRATCH/$disk" bs=1048576 count=0 seek=300 2>/dev/null
    QEMU_ARGS+=(
      -blockdev "driver=raw,node-name=$disk,file.driver=file,file.filename=$SCRATCH/$disk"
      -device "usb-storage,bus=usb.0,port=$number,id=$disk,drive=$disk"
    )
  done
fi

if [[ "$SCENARIO" == volumes ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  for size in 40 300; do
    dd if=/dev/zero of="$SCRATCH/$size" bs=1048576 count=0 seek=$size 2>/dev/null
    QEMU_ARGS+=(-drive "file=$SCRATCH/$size,format=raw,if=virtio")
  done
fi

if [[ "$SCENARIO" == encryption ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  dd if=/dev/zero of="$SCRATCH/empty" bs=1048576 count=0 seek=300 2>/dev/null
  gunzip -c rootfs/testdata/encrypted-by-linux.img.gz > "$SCRATCH/linux"
  for disk in empty linux; do
    QEMU_ARGS+=(-drive "file=$SCRATCH/$disk,format=raw,if=virtio")
  done
fi

if [[ "$SCENARIO" == sd-cards ]]; then
  cp -c "$DISK_IMAGE" "$SCRATCH/copy" 2>/dev/null || cp "$DISK_IMAGE" "$SCRATCH/copy"
  # The sizes of cards are powers of two. Those over 2 GiB count in sectors.
  dd if=/dev/zero of="$SCRATCH/copy" bs=1048576 count=0 seek=4096 2>/dev/null
  for disk in old chip card; do
    dd if=/dev/zero of="$SCRATCH/$disk" bs=1048576 count=0 seek=64 2>/dev/null
  done
  for disk in copy old chip; do
    QEMU_ARGS+=(-drive "file=$SCRATCH/$disk,if=none,id=$disk,format=raw")
  done
  # The capabilities: no DMA for the second, and for the third 64 bits and 8 lines.
  QEMU_ARGS+=(
    -boot d
    -drive "if=none,id=slot"
    -device "sdhci-pci,id=sd0"
    -device "sd-card,bus=/i440FX-pcihost/pci.0/sd0/sd-bus,drive=copy"
    -device "sdhci-pci,id=sd1,capareg=0x05203434"
    -device "sd-card,bus=/i440FX-pcihost/pci.0/sd1/sd-bus,drive=old,spec_version=2"
    -device "sdhci-pci,id=sd2,sd-spec-version=3,capareg=0x157c3434"
    -device "emmc,bus=/i440FX-pcihost/pci.0/sd2/sd-bus,drive=chip"
    -device "sdhci-pci,id=sd3"
    -device "sd-card,bus=/i440FX-pcihost/pci.0/sd3/sd-bus,drive=slot"
  )
fi

if [[ "$SCENARIO" == break-calls ]]; then
  # For disk_check.
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  dd if=/dev/zero of="$SCRATCH/empty" bs=1048576 count=0 seek=64 2>/dev/null
  QEMU_ARGS+=(
    -drive "file=$SCRATCH/empty,if=none,id=empty,format=raw"
    -device "virtio-blk-pci,drive=empty"
  )
fi

if [[ "$SCENARIO" == disks ]]; then
  SCRATCH="$(mktemp -d)"
  trap 'rm -rf "$SCRATCH"' EXIT
  cp -c "$DISK_IMAGE" "$SCRATCH/copy" 2>/dev/null || cp "$DISK_IMAGE" "$SCRATCH/copy"
  for disk in copy sata first second third virtio; do
    [[ $disk == copy ]] || dd if=/dev/zero of="$SCRATCH/$disk" bs=1048576 count=0 seek=64 2>/dev/null
    QEMU_ARGS+=(-drive "file=$SCRATCH/$disk,if=none,id=$disk,format=raw")
  done
  QEMU_ARGS+=(
    -boot d
    -device "ahci,id=ahci0"
    -device "ide-hd,drive=copy,bus=ahci0.0"
    -device "ide-hd,drive=sata,bus=ahci0.3"
    -device "nvme,serial=one,drive=first"
    -device "nvme,id=nvme1,serial=two,mdts=1"
    -device "nvme-ns,drive=second,bus=nvme1,nsid=1"
    -device "nvme-ns,drive=third,bus=nvme1,nsid=3"
    -device "virtio-blk-pci,drive=virtio"
  )
fi

run_machine "$SERIAL_LOG" "${COMMANDS[@]}"
check_log "$SERIAL_LOG" "${EXPECTS[@]}"

if [[ "$SCENARIO" == hdmi ]]; then
  scripts/check_tone.py "$SCRATCH/music.wav" 1000 6 --runs
fi

if [[ "$SCENARIO" == music ]]; then
  # The file once, and then two in the window, with a break in between.
  scripts/check_tone.py "$SCRATCH/music.wav" 1000 6 --runs
fi

if [[ "$SCENARIO" == sound ]]; then
  scripts/check_tone.py "$SCRATCH/usb.wav" 1000 3 --other 400
  scripts/check_tone.py "$SCRATCH/hda.wav" 1000 3
fi

if [[ "$SCENARIO" == screen ]]; then
  scripts/check_screen.py "$SCRATCH/screen.ppm" 160 50
fi
if [[ "$SCENARIO" == sizes ]]; then
  scripts/check_sizes.py 1280x800 "$SCRATCH/start.ppm" 1600x1200 "$SCRATCH/tried.ppm" \
    1280x800 "$SCRATCH/back.ppm" 1600x1200 "$SCRATCH/kept.ppm" 1024x768 "$SCRATCH/small.ppm"
fi
if [[ "$SCENARIO" == "display" ]]; then
  scripts/check_picture.py "$SCRATCH"/{before,picture,other,again,after}.ppm
fi

if [[ "$SCENARIO" == "ext2-reboot" || "$SCENARIO" == session ]]; then
  REBOOT_SERIAL_LOG="${RISTUX_QUICK_REBOOT_SERIAL_LOG:-${SERIAL_LOG%.*}-second.log}"
  run_machine "$REBOOT_SERIAL_LOG" "fs_check kept" "__prompt" "mount" "__prompt" "cat /home/marker" "__prompt"
  [[ "$SCENARIO" != session ]] || check_log "$REBOOT_SERIAL_LOG" "^persisted$" "^again$"
  check_log "$REBOOT_SERIAL_LOG" \
    "Kernel self-test harness passed" \
    "Ext2 mounted from /dev/vda as / with devfs, procfs, and tmpfs overlays." \
    "TTY canonical line ready: root" \
    "^fs_check: [0-9]* passed, 0 failed after a restart$" \
    "/dev/vda on / type ext2" \
    "tmpfs on /tmp"
fi

if [[ "$SCENARIO" == services ]]; then
  REBOOT_SERIAL_LOG="${SERIAL_LOG%.*}-second.log"
  run_machine "$REBOOT_SERIAL_LOG" "services_check again" "__expect services.sh again: " "__prompt"
  check_log "$REBOOT_SERIAL_LOG" "^services.sh again: [0-9]* passed, 0 failed$"
fi

if [[ "$SCENARIO" == disks ]]; then
  REBOOT_SERIAL_LOG="${SERIAL_LOG%.*}-nvme.log"
  QEMU_ARGS=(
    -cdrom "$ISO_IMAGE" $QEMU_FLAGS
    -drive "file=$DISK_IMAGE,if=none,id=hd0,format=raw"
    -device "nvme,serial=root,drive=hd0"
  )
  run_machine "$REBOOT_SERIAL_LOG" "fs_check" "__expect fs_check: " "__prompt"
  check_log "$REBOOT_SERIAL_LOG" \
    "Ext2 mounted from /dev/nvme0n1 as /" \
    "^fs_check: [0-9]* passed, 0 failed$"
fi

[[ -z "${OPTIONS_ISO:-}" ]] || rm -f "$OPTIONS_ISO"
echo "ristux quick fixture '$SCENARIO' passed: $SERIAL_LOG${REBOOT_SERIAL_LOG:+ $REBOOT_SERIAL_LOG}"
