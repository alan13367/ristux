#!/bin/bash
# Checks 'bwrap'. The same lines pass with bubblewrap on Linux, except for those at the end.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "${2:0:600}" "$3"; fi
}
begin=$SECONDS work=/tmp/bwrap_check; rm -rf $work; mkdir -p $work/dir/sub; cd $work || exit 1
echo hello > a; echo inner > dir/sub/b
all=(--ro-bind / / --dev /dev --proc /proc)

is "output and status" "$(bwrap "${all[@]}" sh -c 'cat; exit 7' < a; echo $?)" "hello
7"
is "a signal" "$(bwrap "${all[@]}" sh -c 'kill -9 $$'; echo $?)" 137
is "nothing to run" "$(bwrap "${all[@]}" 2> /dev/null; echo $?)" 1
is "not found" "$(bwrap "${all[@]}" no-such-command 2>&1; echo $?)" \
    "bwrap: execvp no-such-command: No such file or directory
1"
is "an unknown option" "$(bwrap --what 2>&1 | head -n 1)" "bwrap: Unknown option --what"
is "no source" "$(bwrap --bind /none /none true 2>&1; echo $?)" \
    "bwrap: Can't find source path /none: No such file or directory
1"
is "it can be missing" "$(bwrap "${all[@]}" --bind-try /none /none echo yes 2>&1)" yes
is "only for reading" "$(bwrap "${all[@]}" sh -c 'echo x > b' 2>&1 | grep -c 'Read-only file system')" 1
is "for writing" "$(bwrap "${all[@]}" --bind $work/dir $work/dir sh -c 'echo x > dir/x; echo y > y' 2> /dev/null; ls . dir | xargs)" \
    ".: a dir dir: sub x"
rm -f dir/x
is "a part for reading" "$(bwrap --bind / / --ro-bind dir/sub $work/dir/sub sh -c 'echo 1 > dir/c && echo 2 > dir/sub/c' 2> /dev/null; ls dir dir/sub | xargs)" \
    "dir: c sub dir/sub: b"
is "a new place" "$(bwrap "${all[@]}" --tmpfs /tmp --bind $work/dir /tmp/other/place sh -c 'ls /tmp /tmp/other/place; echo z > /tmp/other/place/z; cat /tmp/other/place/sub/b' | xargs; cat dir/z)" \
    "/tmp: other /tmp/other/place: c sub inner
z"
is "empty memory" "$(bwrap "${all[@]}" --tmpfs $work sh -c "ls -A $work; echo x > $work/new; cat $work/new"; ls new 2> /dev/null)" x
is "the order counts" "$(bwrap "${all[@]}" --bind $work/dir/sub /mnt --tmpfs /mnt ls -A /mnt)" ""
echo same > dir/sub/same
is "a system of parts" "$(bwrap --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind-try /lib /lib --ro-bind-try /lib64 /lib64 \
    --ro-bind-try /system /system --dir /empty --symlink empty /link --file 3 /file sh -c 'cat /file; readlink /link; ls -d /link/ /e*; cat /etc/passwd 2>&- || echo none' 3< a)" \
    "hello
empty
/empty
/link/
none"
is "data" "$(bwrap "${all[@]}" --tmpfs /tmp --ro-bind-data 3 /tmp/data sh -c 'cat /tmp/data; echo x > /tmp/data' 3< a 2> /dev/null; echo $?)" "hello
$(bwrap "${all[@]}" --tmpfs /tmp --ro-bind-data 3 /tmp/data sh -c 'echo x > /tmp/data' 3< a 2> /dev/null; echo $?)"
is "rights" "$(bwrap "${all[@]}" --tmpfs /tmp --perms 0700 --dir /tmp/d --perms 0640 --file 3 /tmp/f --dir /tmp/e --chmod 0711 /tmp/e stat -c %a /tmp/d /tmp/f /tmp/e 3< a | xargs)" "700 640 711"
is "closed later" "$(bwrap "${all[@]}" --tmpfs /tmp --dir /tmp/d --remount-ro /tmp sh -c 'echo x > /tmp/d/x' 2> /dev/null || echo no)" no
is "variables" "$(A=1 B=2 bwrap "${all[@]}" --unsetenv A --setenv C 3 sh -c 'echo "$A,$B,$C"')" ",2,3"
is "no variables" "$(A=1 bwrap "${all[@]}" --clearenv --setenv C 3 /bin/env | sort | xargs)" "C=3 PWD=$work"
is "where it starts" "$(bwrap "${all[@]}" pwd; bwrap "${all[@]}" --chdir /var pwd; HOME=/var bwrap "${all[@]}" --tmpfs /tmp pwd)" "$work
/var
/var"
is "no such directory" "$(bwrap "${all[@]}" --chdir /none pwd 2>&1)" "bwrap: Can't chdir to /none: No such file or directory"
is "its name" "$(bwrap "${all[@]}" --argv0 other /bin/sh -c 'tr "\0" " " < /proc/$$/cmdline; :')" "other -c tr \"\\0\" \" \" < /proc/\$\$/cmdline; : "
is "arguments from a file" "$(printf '%s\0' "${all[@]}" --setenv A 'two words' | bwrap --args 0 --setenv B 1 sh -c 'echo "$A,$B"')" "two words,1"
is "devices" "$(bwrap "${all[@]}" sh -c 'echo x > /dev/null && head -c 3 /dev/zero | wc -c; ls /dev/sda /dev/vda /dev/mem 2> /dev/null; echo m > /dev/shm/m; ls /dev/shm')" "3
m"
is "no network" "$(bwrap "${all[@]}" --unshare-all bash -c 'exec 3<> /dev/tcp/10.0.2.2/9' 2>&1 | grep -q 'unreachable' && echo yes)" yes
is "the group of processes" "$(bwrap "${all[@]}" --new-session sh -c 'set -- $(cat /proc/self/stat); [ "$6" != 0 ] && echo yes')" yes
is "status" "$(bwrap "${all[@]}" --json-status-fd 3 sh -c 'exit 4' 3>&1 | sed -E 's/(child-pid": )[0-9]+.*/\1N/')" '{ "child-pid": N
{ "exit-code": 4 }'
is "information" "$(bwrap "${all[@]}" --info-fd 3 sleep 0.2 3>&1 | grep -c 'child-pid": [0-9]')" 1
# It begins when there is something to read.
mkfifo go; (bwrap "${all[@]}" --block-fd 3 echo began > out 3<> go) & sleep 0.3; is "waits" "$(cat out)" ""; echo x > go; wait; is "goes on" "$(cat out)" began
# A filter that lets everything through except for 'mkdir' and 'mkdirat' on x86-64 (EPERM).
le() { printf "\\x$(printf %02x $(($1 & 255)))\\x$(printf %02x $(($1 >> 8)))\\x$(printf %02x $2)\\x$(printf %02x $3)\\x$(printf %02x $(($4 & 255)))\\x$(printf %02x $(($4 >> 8 & 255)))\\x$(printf %02x $(($4 >> 16 & 255)))\\x$(printf %02x $(($4 >> 24 & 255)))"; }
two=258; [ "$(uname -m)" = aarch64 ] && two=34
{ le 32 0 0 0; le 21 1 0 83; le 21 0 1 $two; le 6 0 0 $((0x50001)); le 6 0 0 $((0x7fff0000)); } > filter
is "a filter" "$(bwrap --bind / / --seccomp 3 sh -c 'mkdir n; echo x > m; cat m' 3< filter 2>&1 | sed "s/.*n.*: //")" "Operation not permitted
x"
is "a bad filter" "$(bwrap --bind / / --seccomp 3 true 3< a 2>&1)" "bwrap: Invalid seccomp data, must be multiple of 8"
is "inside of itself" "$(bwrap "${all[@]}" --tmpfs /tmp bwrap --bind / / --tmpfs /tmp/x sh -c 'ls -d /tmp/x' 2>&1)" /tmp/x
is "nothing stays" "$(ls -d /tmp/bwrap-* 2> /dev/null)" ""

if [ "$(uname -s)" = Ristux ]; then
    # On Linux, what the command has started can stay.
    is "the end of all" "$(bwrap "${all[@]}" --unshare-pid sh -c 'sleep 54321 & exit 0'; sleep 0.2; pgrep -f 'sleep 5432[1]')" ""
    is "changes that are forgotten" "$(bwrap --bind / / --overlay-src $work/dir --tmp-overlay $work/dir sh -c 'echo x > dir/c; cat dir/c'; cat dir/c)" "x
1"
    mkdir changes
    is "changes in another place" "$(bwrap --bind / / --overlay-src $work/dir --overlay $work/changes $work/w $work/dir sh -c 'echo x > dir/c; cat dir/c'; cat dir/c changes/files/c)" "x
1
x"
    is "somebody else" "$(bwrap "${all[@]}" --uid 5 true 2>&1; echo $?)" "bwrap: On Ristux, --uid and --gid can only name the user that runs bwrap
1"
    bwrap "${all[@]}" sleep 20 & sleep 0.3; kill $!; wait $! 2> /dev/null; is "a signal for it" $? 143
fi
cd /; rm -rf $work
echo "bwrap.sh: $passed passed, $failed failed, $((SECONDS - begin)) s"
