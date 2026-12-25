#!/bin/sh
# Checks the command `sandbox`. The kernel has its own checks in `sandbox_check`.
passed=0 failed=0
place=$(mktemp -d /root/sandbox.XXXXXX)
common=$(mktemp -d /tmp/project.XXXXXX)
cd "$place" || exit 1
mkdir project other
echo text > project/file
echo hidden > project/.env
echo other > other/file

# is NAME FOUND EXPECTED
is() {
  if [ "$2" = "$3" ]; then
    passed=$((passed + 1))
  else
    failed=$((failed + 1))
    printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"
  fi
}

export MY_API_KEY=secret MY_NAME=name
is "output" "$(sandbox run echo hello)" hello
is "input" "$(echo in | sandbox run cat)" in
sandbox run sh -c 'exit 7'; is "status" $? 7
sandbox run sh -c 'kill -9 $$'; is "signal" $? 137
sandbox run no-such-command 2>/dev/null; is "not found" $? 127
sandbox run /etc/passwd 2>/dev/null; is "not a program" $? 126
sandbox run --memory x true 2>/dev/null; is "bad size" $? 125
sandbox run --read /none true 2>/dev/null; is "missing path" $? 125
sandbox run 2>/dev/null; is "no command" $? 125
is "own /tmp" "$(sandbox run sh -c 'pwd; ls -A /tmp; echo x > /tmp/x; cat /tmp/x')" "/tmp
x"
is "variables" "$(sandbox run sh -c 'echo $MY_API_KEY,$MY_NAME,$TMPDIR')" ",name,/tmp"
is "wanted variables" "$(sandbox run -e MY_API_KEY sh -c 'echo $MY_API_KEY')" secret
is "home" "$(sandbox run sh -c 'cat /root/*/project/file 2>/dev/null || echo none')" none

cd project || exit 1
is "read" "$(sandbox run -r . sh -c 'pwd; cat file')" "$place/project
text"
is "read only" "$(sandbox run -r . sh -c 'echo x 2>/dev/null > file || echo no')" no
is "write" "$(sandbox run -w . sh -c 'echo new > new; cat new')" new
is "it is there" "$(cat new)" new
is "next to it" "$(sandbox run -w . sh -c 'cat ../other/file 2>/dev/null || echo no')" no
is "hide" "$(sandbox run -w . -x .env sh -c 'ls -A; cat .env 2>/dev/null || echo no')" "file
new
no"
is "more paths" "$(sandbox run -w . -r ../other cat ../other/file)" other
ln -s ../other link
is "by a link" "$(sandbox run -r link cat "$place/project/link/file")" other
rm link
cd "$common" || exit 1
echo shared > shared
is "a place in /tmp" "$(sandbox run -w . sh -c 'pwd; cat shared; echo back > back; ls /tmp')" "$common
shared
${common#/tmp/}"
is "what it wrote" "$(cat back)" back
is "a file in /tmp" "$(cd / && sandbox run -r "$common/shared" cat "$common/shared")" shared

is "everything" "$(sandbox run -r / sh -c "cat $place/other/file; ls /tmp")" other
is "everything, but" "$(sandbox run -r / -x "$place" sh -c "ls -d $place 2>/dev/null || echo no")" no
is "the common /tmp" "$(sandbox run -r /tmp cat "$common/shared")" shared

sandbox run --time 1 sleep 20 2>/dev/null; is "time" $? 124
start=$(date +%s)
sandbox run sh -c 'setsid sleep 30 & setsid sleep 30 & exit 3'; is "with others" $? 3
is "they end" $(($(date +%s) - start < 10)) 1
is "none is left" "$(pgrep -c sleep)" 0
sandbox run --memory 64M awk 'BEGIN { s = "x"; while (1) s = s s }' 2>/dev/null
is "memory" $? 137
is "processes" "$(sandbox run -p 3 sh -c 'sleep 5 & sleep 5 & sleep 5 & wait' 2>&1 | grep -c -i -E 'fork|resource|again')" 1
is "disk" "$(sandbox run -w . -d 1M sh -c 'head -c 3000000 /dev/zero > /dev/null; echo ok')" ok
is "network" "$(sandbox run sh -c 'nc -v 10.0.2.2 80 < /dev/null 2>&1 | grep -c -i unreachable')" 1
is "sandbox in a sandbox" "$(sandbox run -w . sandbox run -r . cat shared)" shared
is "no more than outside" "$(sandbox run -r . sandbox run -w . sh -c 'echo x 2>/dev/null > shared || echo no')" no
is "usage" "$(sandbox run -u true 2>&1 | grep -c '^time .* memory .* processes 1$')" 1
is "terminal" "$(sandbox run sh -c 'tty; test -t 2 && echo yes' 2>/dev/tty | tail -1)" yes
sandbox run sleep 20 & sleep 1
kill $!; wait $!; is "told to end" $? 143
is "nothing is left in /tmp" "$(ls -d /tmp/sandbox-* 2>/dev/null)" ""

cd / && rm -r "$place" "$common"
echo "sandbox.sh: $passed passed, $failed failed"
