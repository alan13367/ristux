#!/bin/bash
# Checks 'cron' and 'crontab'. The clock jumps to just before a minute, so that nothing takes long.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "${2:0:400}" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %q in %q\n' "$1" "$3" "${2:0:600}" ;; esac }
until_there() { for _ in {1..60}; do [ -s "$1" ] && return; sleep 0.1; done; }
# Lets the clock go from one minute to the next.
at() { date -s "$1:58" > /dev/null; systemctl restart cron; sleep 3; }
log() { journalctl --no-pager -o cat -u cron | tail -n "${1:-40}"; }

systemctl stop timesync; now=$(date +%s) begin=$SECONDS
work=/tmp/cron_check; rm -rf $work; mkdir -m 777 $work; cd $work
is "it runs" "$(systemctl is-active cron; systemctl is-enabled cron)" "active
enabled"
is "no table" "$(crontab -l 2>&1; echo $?)" "no crontab for root
1"
printf '61 * * * * x\n' > bad
is "a bad one" "$(crontab bad 2>&1; echo $?; crontab -l 2>&1)" '"bad":1: bad minute
errors in crontab file, can'"'"'t install.
1
no crontab for root'
echo '*/5 * * * * true' | crontab -
is "a good one" "$(crontab -l; stat -c '%U %a' /var/spool/cron/crontabs/root /var/spool/cron/crontabs)" "*/5 * * * * true
root 600
root 700"
crontab -r; is "it is gone" "$(ls /var/spool/cron/crontabs)" ""

# As a user
cat > table <<END
WORD="two words"
30 4 * * * echo "\$WORD:\$USER:\$LOGNAME:\$HOME:\$PWD:\$SHELL:\$PATH" > $work/env; id >> $work/env; tty >> $work/env
30 4 * * * cat > $work/input%one%two \%%
* * * * * echo it says this; echo and that >&2; exit 3
31 4 * * * touch $work/later
@reboot touch $work/start
MAILTO=
30 4 * * * echo quiet
END
is "alice has one" "$(su alice -c "crontab $work/table; crontab -l" | cmp - table; crontab -u alice -l | wc -l)" 8
is "not for others" "$(su alice -c 'crontab -u root -l' 2>&1)" "must be privileged to use -u"
is "nobody sees it" "$(su alice -c 'ls /var/spool/cron/crontabs' 2>&1 | grep -c denied)" 1
is "a sandbox cannot leave through it" "$(su alice -c 'cd; sandbox run -- sh -c "echo \"* * * * * x\" | crontab -"' 2>&1 | grep -c 'not running'; crontab -u alice -l | wc -l)" "1
8"
at "2026-07-01 04:29"; until_there env; until_there input
is "what it gets" "$(cat env)" "two words:alice:alice:/home/alice:/home/alice:/bin/sh:/usr/local/bin:/usr/bin:/bin
$(su alice -c id)
not a tty"
is "and as input" "$(cat input)" "one
two %"
is "not yet" "$(ls later start 2>/dev/null)" ""
has "the journal" "$(log)" "(alice) CMDOUT (it says this)
(alice) CMDOUT (and that)
(alice) END (exit status 3: echo it says this; echo and that >&2; exit 3)"
is "nothing of the quiet one" "$(log | grep -c 'CMDOUT (quiet)')" 0
is "only once" "$(rm env; at "2026-07-01 04:30"; ls)" "bad
input
later
table"
echo alice > /etc/cron.deny
is "somebody who may not" "$(su alice -c 'crontab -l' 2>&1)" "crontab: you (alice) are not allowed to use this program"
rm /etc/cron.deny

# The table of the system, and what is in directories
printf '0 5 1 7 * alice id -un > %s/system\n0 5 * * * nobodyhere x\n' $work > /etc/cron.d/check
printf '0 5 * * * root touch %s/evil\n' $work > /etc/cron.d/others; chmod 666 /etc/cron.d/others
cp /etc/cron.d/check /etc/cron.d/check.old
printf '#!/bin/sh\necho daily > %s/daily\n' $work > /etc/cron.daily/check; chmod 755 /etc/cron.daily/check
at "2026-07-01 04:59"; until_there system
is "the user that it names" "$(cat system)" alice
has "somebody who is not there" "$(log)" "(nobodyhere) ERROR (there is no such user)"
is "not what others can change" "$(ls evil 2>/dev/null)" ""
has "which it says" "$(log)" "/etc/cron.d/others: only root may own and change this file"
at "2026-07-01 06:24"; until_there daily; is "each day" "$(cat daily)" daily

# Changes count at once
cat > ed <<END
#!/bin/sh
echo '40 7 * * * touch $work/edited' > "\$1"
END
chmod 755 ed
is "an editor" "$(VISUAL=$work/ed su alice -c "VISUAL=$work/ed crontab -e" 2>&1; crontab -u alice -l)" "crontab: installing new crontab
40 7 * * * touch $work/edited"
at "2026-07-01 07:39"; is "the new one counts" "$(ls edited)" edited
rm /run/cron.reboot; echo "@reboot echo up > $work/start" | crontab -u alice -
systemctl restart cron; until_there start; is "at the start" "$(cat start)" up
rm start; systemctl restart cron; sleep 0.5; is "but not twice" "$(ls start 2>/dev/null)" ""
is "it stays when nothing is on" "$(systemctl stop cron; crontab -u alice -l | wc -l; su alice -c 'crontab -l' 2>&1)" "1
crontab: cron is not running. 'sudo systemctl start cron' starts it"
crontab -u alice -r

cd /; rm -rf $work /etc/cron.d/{check,others,check.old} /etc/cron.daily/check
date -s "@$((now + SECONDS - begin))" > /dev/null; systemctl start cron timesync
echo "cron.sh: $passed passed, $failed failed"
