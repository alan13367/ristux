#!/bin/sh
# Checks the command `undo`. `undo_check` has random changes, and what the kernel does.
passed=0 failed=0
place=$(mktemp -d /root/undo.XXXXXX)
export HOME=$place/home
mkdir -p "$HOME" "$place/project/src"; cd "$place/project" || exit 1
echo one > one; echo two > two; echo inner > src/inner; ln -s one link; printf 'a\nb\n' > src/lines

# is NAME FOUND EXPECTED
is() {
  if [ "$2" = "$3" ]; then
    passed=$((passed + 1))
  else
    failed=$((failed + 1))
    printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"
  fi
}
# The restore point ends a moment after the command.
ended() { for _ in 1 2 3 4 5 6 7 8 9 10; do undo list | grep -q active || return 0; sleep 0.2; done; }

is "nothing yet" "$(undo -y 2>&1)" "undo: nothing has changed here since a restore point"
is "an empty list" "$(undo list)" ""
undo run true; ended; is "no change, no restore point" "$(undo list)" ""
undo run sh -c 'exit 7'; is "status" $? 7
undo run no-such-command 2>/dev/null; is "not found" $? 127
undo run 2>/dev/null; is "no command" $? 125
is "its number" "$(undo run sh -c 'echo ${RESTORE_POINT:+set}')" set
ended

undo run sh -c 'echo 1 > one; rm two link; mkdir new; echo x > new/x; git init -q .; mv src lib; echo c >> lib/lines'
ended
is "changes" "$(undo show | grep -v '\.git')" "D link
A new/
A new/x
M one
R src/ -> lib/
M lib/lines
D two"
is "as a difference" "$(undo show -d lib)" "R src/ -> lib/
--- a/src/lines
+++ b/lib/lines
@@ -1,2 +1,3 @@
 a
 b
+c"
is "without a terminal" "$(undo < /dev/null 2>&1)" \
  "undo: this needs --yes without a terminal; 'undo show' lists the changes"
is "one file" "$(undo -y one; cat one; ls)" "1 change undone; 'undo' takes that back.
one
lib
new
one"
is "one more time" "$(undo -y; cat one)" "1 change undone; 'undo' takes that back.
1"
is "the numbers" "$(undo list | cut -f1,3)" "1	sh -c echo 1 > one; rm two link; mkdir new; echo x > new/x; git init -q .; mv src lib; echo c >> lib/lines
2	undo of 1
3	undo of 2"
is "changed again" "$(undo -y -n 1 one 2>&1)" "M one (also changed later)
undo: nothing was undone; use --force to undo these, too"
undo -y -f -n 1 > /dev/null; is "everything" "$(cat one two src/inner link src/lines; ls -A)" "one
two
inner
one
a
b
link
one
src
two"
cd src || exit 1
is "from inside" "$(undo -y | sed 's/^[0-9]* //'; ls "$place/project")" "changes undone; 'undo' takes that back.
lib
new
one"
cd "$place/project" || exit 1
undo -y > /dev/null; is "and back" "$(ls)" "link
one
src
two"

echo keep > src/keep; chmod 600 two; touch -d 2020-01-02 one
undo run sh -c 'chmod 644 two; echo later > one; rm -r src'; ended
undo -y > /dev/null
is "modes and times" "$(stat -c '%a %n' two; date -r one +%Y-%m-%d; cat src/keep)" "600 two
2020-01-02
keep"
undo drop $(undo list | cut -f1); is "dropped" "$(undo list)$(ls "$HOME/.local/state/undo")" ""
undo drop 99 2>/dev/null; is "no such number" $? 1
undo -n x 2>/dev/null; is "no number" $? 1
undo list -y 2>/dev/null; is "not its option" $? 1

# As long as something runs.
sleep 60 & pid=$!
number=$(undo start -w $pid .); echo while > one
is "active" "$(undo list | grep -c active)" 1
undo drop "$number" 2>/dev/null; is "in use" $? 1
is "undone meanwhile" "$(undo -y > /dev/null; cat one)" one
kill $pid; ended; undo start -w $pid . 2>/dev/null; is "no process" $? 1

# Another volume has its own store.
other=$(mktemp -d /tmp/undo.XXXXXX); cd "$other" || exit 1
echo text > file; undo run rm file; ended
is "in /tmp" "$(undo -y; cat file; LC_ALL=C ls -A)" "1 change undone; 'undo' takes that back.
text
.undo
file"
cd /proc || exit 1
undo run true 2>/dev/null; is "not in /proc" $? 125
is "but if possible" "$(undo run --if-possible echo fine 2>/dev/null)" fine

# Agents work in a sandbox, and what they do can be undone, too. They cannot do this themselves.
cd "$place/project" || exit 1
(unset AGENT_SANDBOX RESTORE_POINT; sh -c 'agent-sh -c "echo agent > one; undo -y; rm two"; agent-sh -c "rm -r src"; :' \
  > "$place/agent" 2>&1)
ended
is "an agent" "$(cat "$place/agent"; undo show)" "undo: nothing has changed here since a restore point
M one
D src/
D src/inner
D src/keep
D src/lines
D two"
undo -y > /dev/null; is "after an agent" "$(cat one two src/inner)" "one
two
inner"
cd / && rm -rf "$place" "$other"
echo "undo.sh: $passed passed, $failed failed"
[ $failed = 0 ]
