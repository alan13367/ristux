#!/bin/bash
# Checks 'strace': what it prints, its options, and that it gives nobody more rights.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "${2:0:600}" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %q in %q\n' "$1" "$3" "${2:0:600}" ;; esac }
# Numbers that are different each time
# Short numbers of processes also get more spaces after them.
plain() { sed -E 's/0x[0-9a-f]{5,}/ADDR/g; s/(pid |Process |si_pid=|kill\() *[0-9]+/\1N/g; s/si_[us]time=[0-9]+/T/g; s/^(kill\(.*\)) +=/\1 =/'; }

begin=$SECONDS work=/tmp/strace_check; rm -rf $work; mkdir $work; cd $work; umask 022
echo hello > a

is "opens and closes" "$(strace -y -e trace=openat,close -o o cat a; grep '/a' o)" "hello
openat(AT_FDCWD<$work>, \"a\", O_RDONLY|O_CLOEXEC) = 3<$work/a>
close(3<$work/a>)$(printf %$((28 - ${#work}))s)= 0"
is "text and its limit" "$(strace -s 4 -e trace=write echo abcdefghi 2>&1 > /dev/null)" 'write(1, "abcd"..., 10)                 = 10
+++ exited with 0 +++'
is "hexadecimal" "$(strace -xx -s 4 -e trace=write echo abc 2>&1 > /dev/null | head -n 1)" \
    'write(1, "\x61\x62\x63\x0a", 4)         = 4'
is "an error" "$(strace -Z -e trace=openat sh -c ': < missing' 2>&1 | grep '"missing"')" \
    'openat(AT_FDCWD, "missing", O_RDONLY|O_CLOEXEC) = -1 ENOENT (No such file or directory)'
is "only what works" "$(strace -z -e trace=openat sh -c ': < missing' 2>&1 | grep -c '"missing"')" 0
has "a start" "$(strace -v -E A=1 -e trace=execve env -i true 2>&1)" 'execve("/usr/bin/env", ["env", "-i", "true"], ["'
is "the end" "$(strace -e trace=none sh -c 'exit 3' 2>&1; echo $?)" "+++ exited with 3 +++
3"
is "a signal at the end" "$( (strace -e trace=none sh -c 'kill -9 $$'; echo $?) 2>&1 | grep -v Killed)" "+++ killed by SIGKILL +++
137"
is "a signal" "$(strace -e trace=kill,rt_sigreturn sh -c 'trap "echo got" USR1; kill -USR1 $$' 2>&1 | plain)" \
    "kill(N, SIGUSR1) = 0
--- SIGUSR1 {si_signo=SIGUSR1, si_code=SI_USER, si_pid=N, si_uid=0} ---
rt_sigreturn({mask=[]})                 = 0
got
+++ exited with 0 +++"
is "no messages" "$(strace -qq -e trace=none -e signal=none sh -c 'kill -CHLD $$' 2>&1)" ""

out=$(strace -f -e trace=execve,exit_group sh -c '/bin/true & wait' 2>&1 | plain)
has "a child" "$out" 'strace: Process N attached'
has "what a child starts" "$out" '[pid N] execve("/bin/true", ["/bin/true"], '
has "the end of a child" "$out" '--- SIGCHLD {si_signo=SIGCHLD, si_code=CLD_EXITED, si_pid=N, si_uid=0, si_status=0, T, T} ---'
strace -ff -o each -e trace=write sh -c 'echo a; (echo b); /bin/echo c' > /dev/null
is "a file for each" "$(cat each.* | grep -c '^write(1, "[abc]\\n", 2)')" 3

is "files by a path" "$(strace -P a -e trace=openat,read cat a 2>&1 > /dev/null | cut -d '(' -f 1 | head -n 2)" "strace: Requested path \"a\" resolved into \"$work/a\"
openat"
is "groups" "$(strace -e trace=%network,%memory -qq cat a 2>&1 | grep -c 'openat\|read(')" 0
is "a pattern" "$(strace -qq -e trace=/^open cat a 2>&1 > /dev/null | cut -d '(' -f 1 | sort -u)" openat
is "all except" "$(strace -qq -e 'trace=!all' cat a 2>&1)" hello
is "a fault" "$(strace -qq -e trace=none -e fault=openat:error=EPERM cat a 2>&1)" "cat: a: Operation not permitted"
is "a fault for later" "$(strace -qq -e trace=write -e inject=write:retval=2:when=2 sh -c 'echo a; echo b; echo c' 2>&1 > /dev/null)" 'write(1, "a\n", 2)                      = 2
write(1, "b\n", 2)                      = 2 (INJECTED)
write(1, "c\n", 2)                      = 2'
is "a signal instead" "$(strace -qq -e trace=none -e signal=none -e inject=write:signal=TERM sh -c 'echo a'; echo $?)" "a
143"

out=$(strace -c -e trace=write,openat,close sh -c 'echo a; echo b' 2>&1 > /dev/null)
is "counts" "$(awk '$NF == "write" { print $4, NF } $NF == "syscall" { print $1, $2 }' <<< "$out")" "% time
2 5"
has "all of them" "$out" " total"
has "calls and counts" "$(strace -C -e trace=write echo a 2>&1 > /dev/null)" 'write(1, "a\n", 2)'
[[ $(strace -tt -T -e trace=write echo a 2>&1 > /dev/null) =~ ^[0-9:]{8}\.[0-9]{6}\ write.*\ \<[0-9]\.[0-9]{6}\> ]]
is "times" $? 0

sleep 5 & strace -p $! -o o & sleep 0.5; kill -INT $!; wait $!; is "leaving" $? 130
has "a program that runs" "$(cat o)" "nanosleep("
has "what goes on" "$(cat /proc/%1/status 2>&1; jobs)" "Running"
kill %1; wait 2> /dev/null
is "nobody" "$(strace -p 999999 2>&1; echo $?)" "strace: attach: ptrace(PTRACE_SEIZE, 999999): No such process
1"
is "no program" "$(strace nothing-here 2>&1; echo $?)" "strace: Cannot find executable 'nothing-here'
1"
is "no such call" "$(strace -e trace=foo true 2>&1; echo $?)" "strace: invalid system call 'foo'
1"

# A program that would run as root does not get this right from somebody who can change it.
cp /bin/id own-id; chown root own-id; chmod 4755 own-id; chmod 777 .
is "rights of a file" "$(su nobody -s /bin/sh -c './own-id -un')" root
is "none when watched" "$(su nobody -s /bin/sh -c 'strace -qq -e trace=none ./own-id -un' 2>&1)" nobody
sleep 5 &
is "programs of others" "$(su nobody -s /bin/sh -c "strace -p $!" 2>&1 | plain)" \
    "strace: attach: ptrace(PTRACE_SEIZE, $!): Operation not permitted"
kill $!; wait 2> /dev/null

cd /; rm -rf $work
echo "strace.sh: $passed passed, $failed failed, $((SECONDS - begin)) s"
