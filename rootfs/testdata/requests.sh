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
is "the address is there" "$(ip -br a show eth0 | awk '{ print $3 }')" 10.0.2.77/24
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

# The log
log=$(as alice 'request --log')
is "what was decided" "$(jq -r .decision <<< "$log" | uniq | tr '\n' ' ')" "too late withdrawn allowed ended refused allowed ended refused "
is "who, why, and the result" "$(jq -c 'select(.reason != "") | [.user, .by, .reason, .command[0], .status]' <<< "$log" | tr '\n' ' ')" '["alice","alice","a fixed address","ip",null] ["alice",null,"a fixed address","ip",0] '
is "the log of somebody else" "$(as other 'request --log')" ""
is "root sees all" "$(request --log)" "$log"

userdel -r other; ip address flush dev eth0; rm -r /tmp/requests
echo "requests.sh: $passed passed, $failed failed"
[ $failed = 0 ]
