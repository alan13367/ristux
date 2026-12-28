#!/bin/bash
# Checks the programs of the desktop that have no scenario of their own. It runs in a terminal of
# the desktop.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
data=~/.local/share/ristux
mkdir -p $data ~/apps/x
cd ~/apps
echo text > 'x/a b.txt'
tar czf x.tar.gz x

# Whether a program shows a window, says nothing, and goes on until somebody ends it.
shows() {
    "$@" > out.txt 2>&1 &
    sleep 1.5
    is "$1 runs" "$(kill -0 $! 2>&1)" ""
    kill $!; wait $! 2> /dev/null
    is "$1 is quiet" "$(cat out.txt)" ""
}
for program in disks system-monitor logs calendar notes characters disk-usage software; do
    shows $program
done
for page in alarms timer stopwatch world; do shows clocks $page; done
shows archives x.tar.gz
shows archives --create x x.tar.gz
shows logs cron
shows calendar 2026-12-28

# What they do not understand
is "a wrong page" "$(clocks nothing > /dev/null 2>&1; echo $?)" 2
is "no archive" "$(archives > /dev/null 2>&1; echo $?)" 2
is "a wrong day" "$(calendar tomorrow > /dev/null 2>&1; echo $?)" 2
is "none without a desktop" "$(env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET XDG_RUNTIME_DIR=/none notes \
    > /dev/null 2>&1; echo $?)" 1

# The panel rings, and tells what begins soon.
pkill -x notices
echo "timer $(($(date +%s) + 3)) Tea" > $data/alarms
sleep 1
is "not yet" "$(grep -c Tea $data/alarms) $(pgrep -cx notices)" "1 0"
sleep 4
is "the timer rang" "$(grep -c Tea $data/alarms) $(pgrep -cx notices)" "0 1"
pkill -x notices
start=$(($(date +%s) + 11 * 60))
printf 'BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:1\r\nSUMMARY:Lunch\r\nDTSTART:%s\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n' \
    "$(date -d @$start +%Y%m%dT%H%M00)" > $data/calendar.ics
for second in $(seq 75); do pgrep -x notices > /dev/null && break; sleep 1; done
is "the calendar reminds" "$(pgrep -cx notices)" 1
is "the calendar stays" "$(grep -c Lunch $data/calendar.ics)" 1
pkill -x notices
rm -r ~/apps $data/alarms $data/calendar.ics
echo "apps.sh: $passed passed, $failed failed"
