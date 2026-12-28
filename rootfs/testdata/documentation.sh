#!/bin/bash
# Checks the documentation in the system, and what it says about missing commands.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }

is "md" "$(printf '# A\n\n- b *c*\n' | md)" "A

  • b c"
is "md with colours" "$(printf '**a**\n' | md -c always | od -An -c | tr -d ' ')" '033[1ma033[m\n'
is "md of nothing" "$(md /none 2>&1; echo $?)" "md: /none: No such file or directory
1"
is "narrow" "$(md -w 60 /etc/AGENTS.md | awk 'length($0) > 60 && !/^    / { n++ } END { print n + 0 }')" 0
has "the guide" "$(md /etc/AGENTS.md)" "sandbox run --write . -- cargo build"
has "man without a topic" "$(man)" "abi"
has "man of a command" "$(man grep)" "--ignore-case"
has "man of a command of others" "$(man ls)" "--all"
has "man of a call" "$(man 2 sandbox_enter)" "System call"
has "man of a document" "$(man abi)" "Records"
has "man of a part of the shell" "$(man getopts)" "getopts OPTIONS NAME"
is "help for all" "$(for name in $(compgen -b); do help "$name" >/dev/null 2>&1 || echo "$name"; done)" ""
is "help" "$(help shift)" "shift: shift [N]
    Drop the first N arguments."
has "man -k" "$(man -k power_cuts)" "kernel"
man no_such_thing 2>/dev/null; is "man of nothing" $? 16
is "help changes nothing" "$(cd /tmp && man touch >/dev/null; ls -- --help 2>/dev/null)" ""
hint=$(node x.js 2>&1); is "a missing command" $? 127
has "what to use instead" "$hint" "There is no JavaScript"
is "an unknown command" "$(nothing_here 2>&1 | wc -l)" 1

# Crashes
cd "$(mktemp -d)" || exit 1
cat > crash.rs <<'END'
#[inline(never)]
fn read_there(place: usize) -> u8 {
    unsafe { std::ptr::read_volatile(place as *const u8) }
}
#[inline(never)]
fn wanted_function(place: usize) -> u8 {
    read_there(place).wrapping_add(1)
}
fn main() {
    if std::env::args().count() > 1 { panic!("on purpose"); }
    println!("{}", wanted_function(8));
}
END
rustc -C panic=abort crash.rs || exit 1
./crash 2>/dev/null; is "status of a crash" $? 139
text=$(crashes)
has "the program" "$text" "/crash (process"
has "the reason" "$text" "SIGSEGV: it used a null pointer, at 0x8"
has "the caller" "$text" "from crash::wanted_function"
has "main" "$text" "from crash::main"
has "registers" "$(crashes -r)" "rip "
./crash 1 2>/dev/null; is "status of a panic" $? 134
has "a panic" "$(crashes)" "from crash::main"
rustc -o unwinds crash.rs || exit 1
has "a trace" "$(RUST_BACKTRACE=1 ./unwinds 1 2>&1)" ": crash::main"
./unwinds 1 2>/dev/null; is "status after unwinding" $? 101
is "only the last" "$(crashes | grep -c '(process')" 1
is "all of them" "$(crashes -a | grep -c '/crash (process')" 2
useradd reader
is "another user" "$(su reader -c crashes 2>&1)" "crashes: no program has crashed"
userdel reader
is "in a sandbox" "$(sandbox run crashes 2>&1)" "crashes: no program has crashed"

for name in $(sed -n '/^#/d; s/\t.*//p' /usr/share/ristux/missing-commands); do
    type "$name" >/dev/null 2>&1 && { failed=$((failed + 1)); echo "FAILED: $name exists"; }
done

# What agents can read
is "ps" "$(ps --json -p 1 | jq -c '.[0] | [.pid, .ppid, .user, .tty, .args]')" '[1,0,"root",null,"/bin/init"]'
is "chosen columns" "$(ps --json -p 1 -o pid,comm=NAME | jq -c .)" '[{"pid":1,"NAME":"init"}]'
is "no processes" "$(ps --json -p 99999999; echo $?)" "[]
1"
is "pkg" "$(pkg list --json | jq -r '.[] | .name + " " + .version')" "$(pkg list)"
is "findmnt" "$(findmnt --json | jq -r '.filesystems[0] | .target, (.children[] | select(.target == "/proc") | .fstype)')" "/
proc"
is "one mount" "$(findmnt -n -o SOURCE,FSTYPE -T /proc/self/status)" "proc proc"
is "the space" "$(findmnt --df --json --bytes / | jq '.filesystems[0].size')" "$(df -B1 --output=size / | tail -n 1 | tr -d ' ')"
is "no such mount" "$(findmnt /nothing; echo $?)" 1
for file in /usr/share/ristux/tools/*.json; do
    command=$(jq -r .command "$file")
    is "$file" "$(jq -r '(.description | length > 0), ([.command | scan("[{][{](.*?)[}][}]")[0]] - (.params | keys) | length)' "$file" | tr '\n' ' ')" "true 0 "
    # `screen` needs a desktop, and does not speak JSON.
    case "$command" in *{{* | screen*) continue ;; esac
    is "$command" "$(sh -c "$command" | jq -s 'length > 0'; echo "${PIPESTATUS[0]}")" "true
0"
done
echo "documentation.sh: $passed passed, $failed failed"
[ $failed = 0 ]
