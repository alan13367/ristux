#!/bin/bash
# Checks 'systemctl', 'journalctl', 'service', and 'logger'.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %q in %q\n' "$1" "$3" "${2:0:600}" ;; esac }
until_is() {
    local what=$1 wanted=$2 text; shift 2
    for _ in $(seq 80); do text=$("$@" 2>&1); [ "$text" = "$wanted" ] && break; sleep 0.1; done
    is "$what" "$text" "$wanted"
}
show() { systemctl show -p "$1" --value "$2"; }
said() { journalctl --no-pager -o cat -u "$1"; }
units=/etc/systemd/system work=/tmp/services last=/var/lib/check-last
if [ "$1" = again ]; then
    # After a restart of the system. Whoever needs another one ended before it, and had all the time.
    is "the end was in order" "$(cat $last)" "later stops
later has ended
first stops
first has ended"
    has "the journal has it" "$(journalctl --no-pager -b -1 -o cat -u check-first)" "Stopped check-first.service"
    is "two starts of the system" "$(journalctl --list-boots | awk 'NR > 1 { print $1 }' | tail -n 2 | tr '\n' ' ')" "-1 0 "
    has "not one from long ago" "$(journalctl -b -99 2>&1; echo $?)" "is not available"
    until_is "what belongs to the start" active systemctl is-active check-first
    is "one after the other" "$(show ActiveState check-later)" active
    systemctl disable --now check-first check-later 2> /dev/null
    rm -rf $units/check-* $last
    echo "services.sh again: $passed passed, $failed failed"; exit
fi
rm -rf $work; mkdir -p $work; cd /
until_is "it runs" running systemctl is-system-running
is "the models run" "$(systemctl is-active models)" active
is "they are enabled" "$(systemctl is-enabled models)" enabled

# A service that stays
cat > $units/check-one.service <<'END'
[Unit]
Description=One for the checks
[Service]
Environment="WORD=a b" NUMBER=7
ExecStartPre=/bin/sh -c 'echo before'
ExecStart=/bin/sh -c 'echo "in $PWD with $0 $1 $WORD as $(id -un)"; echo wrong >&2; sleep 1000 & exec sleep 2000' ${NUMBER}x $NUMBER
ExecReload=/bin/sh -c 'echo reloaded $MAINPID'
WorkingDirectory=/usr/share
User=alice
RuntimeDirectory=check-one
ProtectSystem=strict
[Install]
WantedBy=multi-user.target
END
is "not yet" "$(systemctl is-active check-one; echo $?)" "inactive
3"
is "not enabled" "$(systemctl is-enabled check-one; echo $?)" "disabled
1"
is "it starts" "$(systemctl start check-one; echo $?)" 0
is "it is active" "$(systemctl is-active check-one; echo $?)" "active
0"
main=$(show MainPID check-one)
until_is "its main program" sleep cat /proc/$main/comm
is "its user" "$(stat -c %U /proc/$main)" alice
is "its own directory" "$(stat -c '%U %a' /run/check-one)" "alice 755"
until_is "what it has said" "before
in $(realpath /usr/share) with 7x 7 a b as alice
wrong" sh -c "journalctl --no-pager -o json -u check-one | jq -r 'select(.name == \"sh\") | .message'"
has "warnings" "$(said check-one)" "ProtectSystem in [Service] is not supported"
status=$(systemctl status check-one); is "the status" $? 0
has "a title" "$status" "● check-one.service - One for the checks"
has "a state" "$status" "Active: active (running) since "
has "a main program" "$status" "Main PID: $main (sleep)"
has "all processes" "$status" "sleep 1000"
has "the last lines" "$status" "check-one.service - One for the checks."
is "reload" "$(systemctl reload check-one; echo $?)" 0
until_is "it was reloaded" 1 sh -c "journalctl --no-pager -o cat -u check-one | grep -c 'reloaded $main'"
is "again" "$(systemctl restart check-one; [ "$(show MainPID check-one)" != "$main" ] && echo other)" other
is "it stops" "$(systemctl stop check-one; echo $?; systemctl is-active check-one)" "0
inactive"
until_is "nothing is left" "" pgrep -f 'sleep [12]000'
is "stopping twice" "$(systemctl stop check-one; echo $?)" 0

# Those that fail
unit() { printf '[Service]\n%s\n' "$2" > $units/$1.service; }
unit check-bad 'ExecStart=/bin/nothing'
has "no program" "$(systemctl start check-bad 2>&1; echo $?)" "Job for check-bad.service failed: code=exited, status=203/EXEC"
is "it has failed" "$(systemctl is-failed check-bad; echo $?)" "failed
0"
is "in the list" "$(systemctl --failed --no-legend | cut -d' ' -f1)" check-bad.service
is "the system knows" "$(systemctl is-system-running)" degraded
is "status of a failed one" "$(systemctl status check-bad > /dev/null; echo $?)" 3
systemctl reset-failed; is "forgotten" "$(systemctl is-system-running)" running
unit check-once $'Type=oneshot\nExecStart=/bin/echo first\nExecStart=/bin/sh -c "sleep 0.5; exit 4"\nExecStart=/bin/echo never'
is "one that fails later" "$(systemctl start check-once > /dev/null 2>&1; echo $?)" 1
is "its status" "$(show ExecMainStatus check-once) $(show Result check-once)" "4 exit-code"
is "no more commands" "$(said check-once | grep -c 'first\|never')" 1
unit check-stay $'Type=oneshot\nRemainAfterExit=yes\nExecStart=/bin/touch '$work$'/there\nExecStop=/bin/rm '$work/there
is "it stays active" "$(systemctl start check-stay; show SubState check-stay; ls $work)" "exited
there"
systemctl stop check-stay; is "until it is stopped" "$(show ActiveState check-stay)" inactive
unit check-nobody $'User=nobody-here\nExecStart=/bin/true'
has "no such user" "$(systemctl start check-nobody 2>&1)" "status=217/USER"
unit check-fork $'Type=forking\nExecStart=/bin/true'
has "what is not supported" "$(systemctl start check-fork 2>&1)" "Type=forking is not supported"
is "no such unit" "$(systemctl start nothing 2>&1; echo $?)" "Failed to start nothing.service: Unit nothing.service not found.
5"
is "status of nothing" "$(systemctl status nothing 2>&1; echo $?)" "Unit nothing.service could not be found.
4"

# Starting again
unit check-again $'Restart=on-failure\nRestartSec=100ms\nExecStart=/bin/sh -c "echo run >> '$work$'/runs; exit 1"'
systemctl start check-again 2> /dev/null
until_is "too often" start-limit-hit show Result check-again
is "five times" "$(wc -l < $work/runs)" 5
unit check-kill $'Restart=always\nRestartSec=100ms\nExecStart=/bin/sleep 3000'
systemctl start check-kill; main=$(show MainPID check-kill); kill -9 $main
until_is "after a signal" 1 show NRestarts check-kill
until_is "it is back" active systemctl is-active check-kill
unit check-hard $'TimeoutStopSec=1\nExecStart=/bin/bash -c "trap true TERM; while true; do sleep 0.2; done"'
systemctl start check-hard; sleep 0.5; systemctl stop check-hard
is "one that does not want to end" "$(pgrep -f 'trap true TER[M]')" ""

# With the start of the system
is "enable" "$(systemctl enable check-one 2>&1)" \
    "Created symlink '$units/multi-user.target.wants/check-one.service' → '$units/check-one.service'."
is "enabled" "$(systemctl is-enabled check-one)" enabled
is "disable" "$(systemctl disable --now check-one 2>&1)" "Removed '$units/multi-user.target.wants/check-one.service'."
systemctl mask check-one 2> /dev/null; has "a file is no mask" "$(systemctl mask check-one 2>&1)" "already exists"
is "a mask" "$(systemctl -q mask masked; systemctl start masked 2>&1)" "Failed to start masked.service: Unit masked.service is masked."
systemctl -q unmask masked
mkdir -p $units/check-kill.service.d; printf '[Service]\nExecStart=\nExecStart=/bin/sleep 4000\n' > $units/check-kill.service.d/own.conf
systemctl daemon-reload; systemctl restart check-kill; has "a change in a file of its own" "$(systemctl status check-kill)" "sleep 4000"
printf '[Service]\nExecStart=/bin/sleep 50%%i\n' > $units/check-many@.service
systemctl start check-many@1 check-many@2; is "from one file" "$(pgrep -f 'sleep 50[12]' | wc -l)" 2

# After a crash of what watches them
manager=$(pgrep -f 'systemctl --manager'); kill -9 $manager
until_is "another one comes" running systemctl is-system-running
is "nobody runs twice" "$(pgrep -f 'sleep 4000')" ""
until_is "the models are back" active systemctl is-active models

# At the same time, but in order
now() { date +%s%N; }
for name in a b c d; do unit check-slow-$name $'Type=oneshot\nExecStart=/bin/sleep 0.5'; done
start=$(now); systemctl start check-slow-a check-slow-b check-slow-c check-slow-d; took=$((($(now) - start) / 1000000))
is "four at the same time ($took ms)" $((took >= 500 && took < 1400)) 1
printf '[Unit]\nRequires=check-two.service\nAfter=check-two.service\n[Service]\nExecStart=/bin/sh -c "ls %s; exec sleep 100"\n' $work > $units/check-three.service
printf '[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c "sleep 0.3; touch %s/two"\n' $work > $units/check-two.service
systemctl start check-three; until_is "it needs another one" 1 sh -c "journalctl --no-pager -o cat -u check-three | grep -c '^two$'"
rm $work/two; systemctl restart check-two; until_is "and comes back after it" "active 2" \
    sh -c "echo \$(systemctl is-active check-three) \$(journalctl --no-pager -o cat -u check-three | grep -c '^two$')"
systemctl stop check-two; is "and stops with it" "$(systemctl is-active check-three)" inactive
unit check-two 'ExecStart=/bin/nothing'; sed -i 's/ExecStart=.*/Type=oneshot\nExecStart=\/bin\/false/' $units/check-two.service
has "not without it" "$(systemctl start check-three 2>&1; echo $?)" "it needs check-two.service, which has failed.
1"
systemctl reset-failed

# Whatever a service starts belongs to it, also what leaves its session and its parent
unit check-daemon $'ExecStart=/bin/sh -c "(setsid sleep 5000 &); exec sleep 6000"'
systemctl start check-daemon; until_is "both are there" 2 sh -c "pgrep -f 'sleep [56]000$' | wc -l"
is "and count" "$(show TasksCurrent check-daemon)" 2
systemctl stop check-daemon; is "both are gone" "$(pgrep -f 'sleep [56]000$')" ""
unit check-daemon $'KillMode=process\nExecStart=/bin/sh -c "(setsid sleep 5000 &); exec sleep 6000"'
systemctl start check-daemon; until_is "again both" 2 sh -c "pgrep -f 'sleep [56]000$' | wc -l"
systemctl stop check-daemon; is "only the main one ends" "$(pgrep -f 'sleep [56]000$' | wc -l)" 1
pkill -f 'sleep 5000$'

# Limits
unit check-large $'MemoryMax=32M\nExecStart=/bin/sh -c "x=$(yes | head -c 100M); echo $${#x}; sleep 50"'
systemctl start check-large; until_is "too much memory" oom-kill show Result check-large
unit check-loud 'ExecStart=/bin/sh -c "yes | head -n 300000; exec sleep 8000"'
systemctl start check-loud; until_is "one that says too much" 10001 sh -c "journalctl --no-pager -o cat -u check-loud | grep -c '^y$\|Started'"
systemctl stop check-loud
is "the limit" "$(show MemoryMax check-large)" $((32 << 20))
unit check-many-tasks $'TasksMax=5\nExecStart=/bin/bash -c "for i in 1 2 3 4 5 6 7 8; do sleep 7000 & done; wait"'
systemctl start check-many-tasks 2> /dev/null; sleep 0.5
is "not too many programs" "$(($(pgrep -f 'sleep 7000$' | wc -l) < 5))" 1
systemctl stop check-many-tasks 2> /dev/null
unit check-limits $'Type=oneshot\nNice=7\nLimitNOFILE=77\nAllowedCPUs=0\nExecStart=/bin/sh -c "ulimit -n; nice; nproc"'
systemctl start check-limits; is "files, priority, and processors" "$(said check-limits | grep -x '[0-9]*')" "77
7
1"

# Timers
timer() { printf '[Timer]\n%s\n[Install]\nWantedBy=timers.target\n' "$2" > $units/$1.timer; }
unit check-tick $'Type=oneshot\nExecStart=/bin/sh -c "echo tick >> '$work$'/ticks"'
timer check-tick $'OnActiveSec=200ms\nOnUnitActiveSec=300ms'
is "enabled for the timers" "$(systemctl enable --now check-tick.timer 2>&1)" \
    "Created symlink '$units/timers.target.wants/check-tick.timer' → '$units/check-tick.timer'."
is "it waits" "$(show SubState check-tick.timer)" waiting
has "in the list" "$(systemctl list-timers --no-legend)" "check-tick.timer"
sleep 2; ticks=$(wc -l < $work/ticks); is "again and again ($ticks)" $((ticks >= 3 && ticks <= 8)) 1
systemctl disable --now check-tick.timer 2> /dev/null; ticks=$(wc -l < $work/ticks); sleep 0.6
is "until it stops" "$(wc -l < $work/ticks)" "$ticks"
timer check-tick 'OnCalendar=2098-02-03 04:05'
# It was started often enough for now.
systemctl reset-failed check-tick
systemctl start check-tick.timer
has "a date" "$(systemctl list-timers --no-legend)" "Mon 2098-02-03 04:05:00"
rm $work/ticks; before=$(date +%s); date -s '2098-02-03 04:04:59' > /dev/null
until_is "it comes when the clock is set" tick cat $work/ticks
date -s "@$((before + 3))" > /dev/null; systemctl stop check-tick.timer
timer check-tick 'OnCalendar=sometimes'
has "one that never comes" "$(systemctl start check-tick.timer 2>&1; echo $?)" "does not say when it runs out"
is "updates have one" "$(systemctl is-active updates.timer)" active

# The journal
logger -t check -p user.err "a mistake"; echo "from a pipe" | logger -t check
is "a message" "$(journalctl --no-pager -t check -o cat)" "a mistake
from a pipe"
is "only mistakes" "$(journalctl --no-pager -t check -p err -o cat)" "a mistake"
is "the last one" "$(journalctl --no-pager -t check -n 1 -o cat)" "from a pipe"
is "nothing in the future" "$(journalctl --no-pager -t check --since '2099-01-01')" "-- No entries --"
is "since then" "$(journalctl --no-pager -t check --since '1 min ago' -o cat | wc -l)" 2
has "with a date" "$(journalctl --no-pager -t check -n 1)" "check["
(timeout 3 journalctl -f -t check -o cat > $work/follow) & sleep 1; logger -t check followed; wait
has "it follows" "$(cat $work/follow)" followed
logger -t check $'two\nlines \e[31m'; is "no control characters" "$(journalctl --no-pager -t check -n 1 | grep -c $'\e')" 0

# Not for everybody
has "others cannot start" "$(su alice -c 'systemctl start check-kill' 2>&1; echo $?)" "only root can do that"
is "but look" "$(su alice -c 'systemctl is-active models')" active
useradd stranger 2> /dev/null
has "strangers cannot read" "$(su stranger -c 'journalctl -n 1' 2>&1)" "only root and the group 'adm'"
is "others can" "$(su alice -c 'journalctl --no-pager -t check -n 2 -o cat | head -n 1')" two
has "not from a sandbox" "$(sandbox run --read / -- systemctl start check-kill 2>&1; echo $?)" "1"
is "really not" "$(systemctl is-active check-kill)" inactive
is "the old way" "$(service models status > /dev/null; echo $?)" 0
is "which comes first" "$(systemctl get-default)" multi-user.target

systemctl stop check-many@1 check-many@2 2> /dev/null
rm -rf $units/check-* $work; systemctl reset-failed
# For the restart of the system
last_unit() {
    cat > $units/check-$1.service <<END
[Unit]
After=$2
[Service]
ExecStart=/bin/sh -c "trap 'sleep 0.5; echo $1 has ended >> $last; exit' TERM; while :; do sleep 0.1; done"
ExecStop=/bin/sh -c "echo $1 stops >> $last"
[Install]
WantedBy=multi-user.target
END
}
last_unit first; last_unit later check-first.service
rm -f $last; systemctl enable --now check-first check-later 2> /dev/null
is "two for the end" "$(systemctl is-active check-first check-later | sort -u)" active
userdel -r stranger 2> /dev/null
echo "services.sh: $passed passed, $failed failed"
