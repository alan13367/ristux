#!/bin/bash
# Checks 'timedatectl', 'localectl', and the service that keeps the clock right, with a time server of its own.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %q in %q\n' "$1" "$3" "${2:0:600}" ;; esac }
# near WHAT SECONDS WANTED: at most two seconds away
near() { local far=$(($2 - $3)); is "$1 ($far s)" "$((far >= -2 && far <= 2))" 1; }
until_has() {
    local what=$1 wanted=$2 text; shift 2
    for _ in $(seq 100); do text=$("$@" 2>&1); case $text in *"$wanted"*) break ;; esac; sleep 0.1; done
    has "$what" "$text" "$wanted"
}
work=/tmp/clock; mkdir -p $work; cd $work || exit 1
settings=/etc/systemd/timesyncd.conf
cp $settings kept.conf
systemctl stop timesync
is "the unit" "$(systemctl is-enabled systemd-timesyncd)" enabled

# A server that is ahead by what the file says. It answers wrongly if that has a word, too.
cat > server.py <<'END'
import socket, struct, time
server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
server.bind(("127.0.0.1", 123))
while True:
    question, client = server.recvfrom(100)
    words = open("ahead").read().split()
    real = time.clock_gettime(time.CLOCK_MONOTONIC) + float(open("base").read())
    now = real + float(words[0]) + 2208988800
    stamp = struct.pack(">II", int(now) & 0xffffffff, int(now % 1 * 2**32))
    way = words[1] if len(words) > 1 else ""
    if way == "silent":
        continue
    secret = b"12345678" if way == "forged" else question[40:48]
    stratum = 0 if way == "busy" else 3
    server.sendto(bytes([0x24, stratum, 6, 0xec]) + bytes(20) + secret + stamp + stamp, client)
END
python3 -c 'import time; print(time.time() - time.clock_gettime(time.CLOCK_MONOTONIC))' > base
real() { python3 -c 'import time; print(int(time.clock_gettime(time.CLOCK_MONOTONIC) + float(open("base").read())))'; }
echo 0 > ahead
python3 server.py & server=$!
printf '[Time]\nNTP=127.0.0.1\nFallbackNTP=127.0.0.1\n' > $settings
ask() { rm -f /run/timesync; systemctl reset-failed timesync; systemctl restart timesync; }

# A clock that is far off
date -s '2031-05-06 07:08:09' > /dev/null
ask; until_has "an answer" "127.0.0.1 (127.0.0.1)" timedatectl timesync-status
near "the clock is right again" "$(date +%s)" "$(real)"
has "it says so" "$(journalctl --no-pager -o cat -u timesync)" "The clock was wrong by -"
has "status" "$(timedatectl)" "System clock synchronized: yes"
has "the service" "$(timedatectl)" "NTP service: active"
is "show" "$(timedatectl show -p NTPSynchronized --value)" yes
echo 86400 > ahead
ask; until_has "a day" "86" sh -c 'timedatectl timesync-status | grep Offset'
near "it goes with the server" "$(date +%s)" "$(($(real) + 86400))"
echo 0 > ahead
ask; until_has "back" "-86" sh -c 'timedatectl timesync-status | grep Offset'
near "as before" "$(date +%s)" "$(real)"

# A small difference takes its time
echo 0.205 > ahead
ask; until_has "a small one" "20" sh -c 'timedatectl timesync-status | grep Offset'
is "no jump" "$(python3 -c 'import time
wall = lambda: time.time() - time.clock_gettime(time.CLOCK_MONOTONIC) - float(open("base").read())
first = wall(); time.sleep(4); second = wall()
print(first < 0.1, 0.001 < second - first < 0.004)')" "True True"

# Only a process without rights talks to servers
echo "0 silent" > ahead
ask; until_has "who asks" "timesync" sh -c "ps -eo user,args | grep -e '--as[k]'"
is "who sets the clock" "$(ps -eo user,args | grep -c -e '^root .*--servic[e]')" 1
echo 0 > ahead

# Answers that do not count
date -s '2031-05-06 07:08:09' > /dev/null
for way in forged busy silent; do
    echo "0 $way" > ahead
    ask; sleep 1.5
    is "$way" "$(date +%Y)" 2031
done
echo 0 > ahead
until_has "it asks again" "127.0.0.1" timedatectl timesync-status
near "and is right" "$(date +%s)" "$(real)"

# By hand
has "not while the service runs" "$(timedatectl set-time 12:00 2>&1)" "Automatic time synchronization is enabled"
timedatectl set-ntp no
is "set-ntp" "$(timedatectl show -p NTP --value) $(systemctl is-enabled timesync)" "no disabled"
timedatectl set-time '2030-01-02 03:04:05'
is "set-time" "$(date '+%F %H:%M')" "2030-01-02 03:04"
has "a wrong time" "$(timedatectl set-time 2030-02-30 2>&1)" "Failed to parse time"
zone=$(readlink /etc/localtime)
timedatectl set-timezone Asia/Tokyo
is "set-timezone" "$(date +%Z) $(timedatectl show -p Timezone --value)" "JST Asia/Tokyo"
has "no zone" "$(timedatectl set-timezone ../../etc/passwd 2>&1)" "Invalid or not installed time zone"
is "zones" "$(timedatectl list-timezones | grep -c -x -e Europe/Madrid -e UTC)" 2
before=$(date +%s)
timedatectl set-local-rtc 1
near "a local clock changes nothing" "$(date +%s)" "$before"
has "it is known" "$(timedatectl)" "RTC in local TZ: yes"
timedatectl set-local-rtc 0
near "and back" "$(date +%s)" "$before"
rm /etc/localtime; [ -n "$zone" ] && ln -s "$zone" /etc/localtime
has "not everybody" "$(su alice -c 'timedatectl set-time 12:00' 2>&1)" "Only root"
has "but this" "$(su alice -c timedatectl 2>&1)" "Time zone"

date -s "@$(real)" > /dev/null
kill $server
cp kept.conf $settings
timedatectl set-ntp yes
is "on again" "$(systemctl is-active timesync)" active

# The language of the system
[ -e /etc/locale.conf ] && cp /etc/locale.conf .
localectl set-locale es_ES.UTF-8 LC_TIME=de_DE.UTF-8
is "the file" "$(cat /etc/locale.conf)" $'LANG=es_ES.UTF-8\nLC_TIME=de_DE.UTF-8'
has "status of the language" "$(localectl)" "System Locale: LANG=es_ES.UTF-8"
is "a login gets it" "$(env -u LANG su -l alice -c 'echo $LANG')" es_ES.UTF-8
is "unless it has one" "$(LANG=fr_FR.UTF-8 su -l alice -c 'echo $LANG')" fr_FR.UTF-8
for wrong in es LC_ALL=es_ES.UTF-8 'LANG=a;b.UTF-8' ../x.UTF-8; do
    localectl set-locale "$wrong" 2> /dev/null; is "not $wrong" $? 1
done
is "nothing has changed" "$(localectl | grep -c es_ES)" 1
has "not everybody" "$(su alice -c 'localectl set-locale C.UTF-8' 2>&1)" "Permission denied"
is "languages" "$(localectl list-locales | grep -c -x -e C.UTF-8 -e fr_FR.UTF-8)" 2
is "keyboards" "$(localectl list-keymaps | grep -c -x -e us -e es)" 2
rm /etc/locale.conf; [ -e locale.conf ] && cp locale.conf /etc
cd /; rm -r $work
echo "clock.sh: $passed passed, $failed failed"
