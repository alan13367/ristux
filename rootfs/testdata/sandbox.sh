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
is "two processors" "$(sandbox run --cpus 2 nproc)" 2
is "as many as there are" "$(sandbox run --cpus 999 nproc)" "$(nproc)"
sandbox run --cpus 0 true 2>/dev/null; is "no processors" $? 125
sandbox run --read /none true 2>/dev/null; is "missing path" $? 125
sandbox run 2>/dev/null; is "no command" $? 125
is "own /tmp" "$(sandbox run sh -c 'pwd; ls -A /tmp; echo x > /tmp/x; cat /tmp/x')" "/tmp
x"
is "variables" "$(sandbox run sh -c 'echo $MY_API_KEY,$MY_NAME,$TMPDIR')" ",name,/tmp"
is "wanted variables" "$(sandbox run -e MY_API_KEY sh -c 'echo $MY_API_KEY')" secret
is "home" "$(sandbox run sh -c 'cat /root/*/project/file 2>/dev/null || echo none')" none

is "own home" "$(sandbox run sh -c 'ls -A ~; echo x > ~/.x; cat ~/.x; mkdir ~/.cache'; ls ~/.x 2>/dev/null)" x
is "home and a place in it" "$(cd ~ && sandbox run -r "$place/other" sh -c "pwd; ls -A; cat $place/other/file")" "$HOME
${place#$HOME/}
other"
is "the real home" "$(sandbox run -r ~ sh -c 'ls -A ~' | grep -c "${place#$HOME/}")" 1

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
# Nobody gets the screen with it, and without a GPU nothing at all.
gpu=/dev/dri/renderD128
is "no GPU" "$(sandbox run sh -c "head -c 0 $gpu 2>/dev/null || echo no")" no
is "the GPU" "$(sandbox run --gpu sh -c "head -c 0 $gpu 2>/dev/null && echo yes")" "$(test -e $gpu && echo yes)"
is "but no screen" "$(sandbox run --gpu sh -c 'head -c 0 /dev/dri/card0 2>/dev/null || echo no')" no
is "terminal" "$(sandbox run sh -c 'tty; test -t 2 && echo yes' 2>/dev/tty | tail -1)" yes
# Layers
export XDG_STATE_HOME=$place/state
cd "$place" && mkdir -p code/src code/old && cd code || exit 1
echo one > src/one; echo two > src/two; echo old > old/file; printf 'a\nb\nc\n' > text
find . -type f -exec cksum {} + | sort > ../before
work='echo changed > src/one; rm -r old; mkdir new; echo x > new/x; printf "a\nB\nc\n" > text; echo two > src/two; mv src/two src/moved'
sandbox run -l first -w . sh -c "$work"; is "work in a layer" $? 0
is "nothing has changed" "$(find . -type f -exec cksum {} + | sort | cmp - ../before && echo same)" same
is "changes" "$(sandbox changes first)" "A new/
A new/x
D old/
A src/moved
M src/one
D src/two
M text"
is "a difference" "$(sandbox changes --diff first | grep '^[-+]' | tail -4)" "--- a/text
+++ b/text
-b
+B"
is "go on" "$(sandbox run -l first sh -c 'pwd; cat src/one; ls')" "$place/code
changed
new
src
text"
is "the list" "$(sandbox layers)" "first	$place/code"
sandbox run -l second -w . sh -c 'echo other > src/one; echo y > y'
cp -r . ../expected; (cd ../expected && sh -c "$work")
sandbox apply first; is "apply" $? 0
is "as without a layer" "$(diff -r . ../expected && echo same)" same
is "it is gone then" "$(sandbox changes first 2>&1)" "sandbox: there is no layer 'first'"
is "others have changed it" "$(sandbox apply second 2>&1)" "M src/one (also changed outside)
sandbox: nothing was applied; use --force to replace these"
is "and nothing happened" "$(cat src/one; ls y 2>/dev/null)" changed
sandbox drop second; is "drop" $? 0
is "none is left" "$(sandbox layers)" ""
sandbox run -l third -w . sleep 3 & sleep 1
is "in use" "$(sandbox drop third 2>&1)" "sandbox: the layer is in use"
wait; sandbox drop third
is "no directory" "$(sandbox run -l new true 2>&1)" "sandbox: a new layer needs a directory, as in --write=."
is "a file" "$(sandbox run -l new -w text true 2>&1)" "sandbox: text: a layer can only cover directories"
is "a bad name" "$(sandbox run -l ../x -w . true 2>&1 | cut -c1-30)" "sandbox: '../x' is no name for"

# Directories that move, and an interrupted 'apply'
git init -q . 2>/dev/null; git config user.name x; git config user.email x@x
mkdir -p lib/deep; echo 1 > lib/one; echo 2 > lib/deep/two; git add -A; git commit -qm first
work='git mv lib crate && mv crate/deep . && echo 3 > crate/three && mkdir lib && echo x > lib/x &&
git add -A && git commit -qm moved'
sandbox run -l move -w . sh -c "$work"; is "git mv in a layer" $? 0
is "moved" "$(sandbox changes move | grep -v '\.git/')" "R lib/ -> crate/
A crate/three
R lib/deep/ -> deep/
A lib/
A lib/x"
is "as a difference" "$(sandbox changes --diff move | grep -v '\.git/' | grep -E '^(R |[+]{3} b/[cl]|[+].$)')" "R lib/ -> crate/
+++ b/crate/three
+3
R lib/deep/ -> deep/
+++ b/lib/x
+x"
between=.sandbox-move-0
echo mine > $between; sandbox apply move 2>/dev/null; is "something is in the way" $? 1
partly="sandbox: only a part of the layer was applied; apply it again to go on"
is "no commands then" "$(sandbox run -l move true 2>&1)" "$partly"
is "no list" "$(sandbox changes move 2>&1)" "$partly"
is "not dropped" "$(sandbox drop move 2>&1)" "$partly"
rm $between; mkdir -p deep/other; sandbox apply move 2>/dev/null; is "later, too" $? 1
is "nothing is lost" "$(cat crate/one $between/*/two)" "1
2"
rm -r deep; sandbox apply move; is "go on" $? 0
is "all is there" "$(ls -A; cat crate/one crate/three deep/two lib/x; git status --short)" ".git
crate
deep
lib
new
src
text
1
3
2
x"
is "a whole repository" "$(git fsck 2>&1 | grep -v dangling; git log --format=%s -1)" moved
rm -rf .git crate deep lib
is "nothing is kept" "$(ls -A "$XDG_STATE_HOME/sandbox")" ""

cd "$common" || exit 1
sandbox run -l tmp -w . sh -c 'echo layer > shared; rm back; echo z > /tmp/z'
is "a place in /tmp" "$(cat shared; sandbox changes tmp)" "shared
D back
M shared"
is "a sandbox in it" "$(sandbox run -l tmp sandbox run -w . sh -c 'echo inner >> shared; cat shared')" "layer
inner"
sandbox apply tmp; is "apply it" "$(cat shared; ls)" "layer
inner
shared"

# The record
mkdir -p "$place/rec" && cd "$place/rec" || exit 1
sandbox run -o ../log -l rec -w . sh -c '/bin/echo "a b" > x; false; sleep 9 & sleep 1; kill $!; wait; nc -w 1 10.0.2.2 9 2>/dev/null; exit 5'
is "status with a record" $? 5
is "programs" "$(jaq -r 'select(.event == "start") | .args | join(" ")' ../log | grep -v '^sh' | sort)" "/bin/echo a b
nc -w 1 10.0.2.2 9
sleep 1
sleep 9"
is "how they ended" "$(jaq -c 'select(.event == "end") | [.status, .signal]' ../log | sort | tr '\n' ' ')" "[0,null] [0,null] [1,null] [5,null] [null,15] "
is "connections" "$(jaq -r 'select(.event == "connection") | "\(.protocol) \(.address) \(.refused)"' ../log)" "tcp 10.0.2.2:9 true"
is "changes in it" "$(jaq -r 'select(.event == "change") | "\(.kind) \(.path)"' ../log)" "added $place/rec/x"
sandbox drop rec
sandbox run -o /none/log true 2>/dev/null; is "no place for a record" $? 125

sandbox run sleep 20 & sleep 1
kill $!; wait $!; is "told to end" $? 143
is "nothing is left in /tmp" "$(ls -d /tmp/sandbox-* 2>/dev/null)" ""

# One for all commands of a program, and the shell for agents that uses it
mkdir -p "$place/agent/work" "$place/agent/.ssh" && cd "$place/agent/work" || exit 1
echo key > ../.ssh/id
cat > ../agent <<'END'
agent-sh -c 'echo file > new; echo mine > ~/mine; tmux new-session -d -s job "sleep 1; echo done > job; sleep 100"'
agent-sh -c 'cat new ~/mine ~/.ssh/id; tmux ls -F "#S"; agent-sh -c "echo inside"; exit 3' 2>&1; echo $?
TMUX_TMPDIR= tmux new-session -d -s outside 'sleep 100'
agent-sh -c 'TMUX_TMPDIR= tmux ls' 2>&1
TMUX_TMPDIR= tmux kill-server
{ for i in 1 2 3 4 5; do agent-sh -c 'sleep 0.1; echo x' & done; wait; } | wc -l
sleep 1; cat job; pgrep -c -x sleep
END
is "commands of an agent" "$(unset XDG_STATE_HOME; HOME="$place/agent" bash ../agent)" "file
mine
cat: $place/agent/.ssh/id: No such file or directory
job
inside
3
error connecting to /tmp/tmux-0/default (Permission denied)
5
done
1"
sleep 2; is "they end with it" "$(pgrep -x -a sleep; ls -A ../.local/state/sandbox)" ".lock"
cd "$place" && is "a share of the disk" "$(sandbox run --write . --disk 1% sh -c 'dd if=/dev/zero of=big bs=1M count=2000 2>&1 | grep -o "No space.*"; ls big'; rm big; sandbox run -d 0% true 2>&1)" "No space left on device
big
sandbox: not a size: '0%'"
for i in 1 999999; do sandbox run --with $i true 2>/dev/null; is "nobody to belong to" $? 125; done

cd / && rm -r "$place" "$common"
echo "sandbox.sh: $passed passed, $failed failed"
