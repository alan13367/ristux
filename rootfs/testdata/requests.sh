#!/bin/bash
# Checks 'request'. Somebody has to press the keys that the scenario 'requests' of
# scripts/quick_fixture.sh sends after each "ready N".
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
as() { su "$1" -c "$2" 2>&1; }

for i in 1 2 3 4 5 6 7 8 9 10; do [ -S /run/requests.sock ] && break; sleep 0.5; done
yes secret | head -n 2 | passwd alice > /dev/null 2>&1
useradd -m other
mkdir -p /tmp/requests; chmod 777 /tmp/requests; cd /tmp/requests || exit 1

# Without an answer
is "no such command" "$(as alice 'request nosuchcommand; echo $?')" "request: nosuchcommand: command not found
127"
has "no command" "$(as alice 'request')" "a command is needed"
has "nobody answers" "$(as alice 'request -t 2 touch /tmp/requests/never; echo $?')" "nobody has answered in time, so nothing was run
125"
as alice 'request -t 100 touch /tmp/requests/never & sleep 1; kill $!; wait' > /dev/null
sleep 1
is "nothing was run" "$(ls /tmp/requests)" ""

# A program cannot answer itself
has "it cannot read the question" "$(as alice 'cat /dev/tty8')" "Permission denied"
has "it cannot type the answer" "$(as alice 'echo y > /dev/tty8')" "Permission denied"
has "it cannot use the keyboard" "$(as alice 'cat /dev/input/event0 /dev/keyboard')" "Permission denied"
has "it cannot change the log" "$(as alice 'echo > /var/log/requests.jsonl')" "Permission denied"
has "it cannot be the service" "$(as alice 'request serve')" "only the system"
has "it cannot end the service" "$(as alice 'kill $(pgrep -f "request serve")')" "not permitted"
has "a sandbox cannot ask" "$(as alice 'sandbox run -- request id')" "sandbox run --requests"

# A person allows it
echo "ready 1"
is "an address" "$(as alice 'request -r "a fixed address" ip address replace 10.0.2.77/24 dev eth0; echo $?' | tail -n 1)" 0
is "the address is there" "$(ip -br a show eth0 | grep -c ' 10.0.2.77/24')" 1
is "the screen is back" "$(cat /sys/class/tty/tty0/active 2>/dev/null || echo tty1)" tty1

# A person refuses it
echo "ready 2"
is "a reason" "$(as alice 'request rm -r /home; echo $?' | tail -n 2)" "request: refused: not now
125"

# The script changes while somebody reads it
echo 'echo good' > x.sh; chown alice x.sh
echo "ready 3"
(sleep 6; echo 'echo bad' > x.sh) &
has "a change is noticed" "$(as alice 'cd /tmp/requests; request sh x.sh; echo $?')" "was changed after it was shown, so nothing was run
125"
wait

# From a sandbox without a network, with an input, both outputs, and a status
echo "ready 4"
is "from a sandbox" "$(as alice 'cd /tmp/requests; echo "from here" | sandbox run --requests -- request -i sh -c "cat; id -u; tty; echo \$SUDO_USER \$PWD; echo wrong >&2; exit 7" 2>&1; echo $?' | grep -v waiting)" "from here
0
not a tty
alice /tmp
wrong
7"

# A wrong password
echo "ready 5"
has "a wrong password" "$(as alice 'request touch /tmp/requests/never; echo $?')" "refused: the password was wrong
125"
is "still nothing was run" "$(ls /tmp/requests)" x.sh

# A way back
cp /etc/hosts /tmp/requests/hosts; mkdir /etc/undo; echo old > /etc/undo/gone; chmod 640 /etc/undo/gone
echo "ready 6"
text=$(as alice 'request sh -c "echo 10.9.9.9 new >> /etc/hosts; rm -r /etc/undo; echo x > /etc/undo-new"')
has "what was changed" "$text" "changed /etc/hosts, /etc/undo, /etc/undo-new, /etc/undo/gone; 'request undo "
number=${text##*request undo }; number=${number%%\'*}
is "what was before is secret" "$(as alice "cat /var/lib/requests/$number.json" | grep -c 'Permission denied')" 1
has "a wrong number" "$(request undo 999999 2>&1; echo $?)" "nothing is kept with the number 999999
125"
has "no number" "$(as alice 'request undo')" "needs the number"
echo y > /etc/undo-new
has "changed again" "$(request undo "$number" 2>&1)" "/etc/undo-new was changed again since then, so nothing was undone"
is "nothing was undone" "$(grep -c 10.9.9.9 /etc/hosts)" 1
echo x > /etc/undo-new
echo "ready 7"
has "undone" "$(as alice "request undo $number; echo \$?")" "would put this back
0"
is "a file is as before" "$(cmp /etc/hosts /tmp/requests/hosts && echo same)" same
is "a new one is gone" "$(ls /etc/undo-new 2>/dev/null)" ""
is "a removed one is back" "$(cat /etc/undo/gone; stat -c %a /etc/undo/gone)" "old
640"
request undo $((number + 1)); is "and forth again" "$(grep -c 10.9.9.9 /etc/hosts; ls -d /etc/undo 2>/dev/null)" 1
cp /tmp/requests/hosts /etc/hosts; rm -f /etc/undo-new

# The log
log=$(as alice 'request --log')
is "what was decided" "$(jq -r .decision <<< "$log" | uniq | tr '\n' ' ')" "too late withdrawn allowed ended refused allowed ended refused allowed ended allowed ended "
is "what can be undone" "$(jq -r "select(.undo) | .changes[0]" <<< "$log" | uniq)" /etc/hosts
is "who, why, and the result" "$(jq -c 'select(.reason != "") | [.user, .by, .reason, .command[0], .status]' <<< "$log" | tr '\n' ' ')" '["alice","alice","a fixed address","ip",null] ["alice",null,"a fixed address","ip",0] '
is "the log of somebody else" "$(as other 'request --log')" ""
is "root sees all" "$(request --log)" "$log"

userdel -r other; ip address flush dev eth0; rm -r /tmp/requests
echo "requests.sh: $passed passed, $failed failed"
[ $failed = 0 ]
