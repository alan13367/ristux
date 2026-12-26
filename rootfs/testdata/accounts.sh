#!/bin/bash
# Checks 'useradd', 'usermod', 'userdel', 'groupadd', 'groupmod', 'groupdel', 'gpasswd', 'chage',
# 'chpasswd', 'chsh', 'adduser', 'newgrp', and 'sg'. Everything they make is gone at the end.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
user() { grep "^$1:" /etc/passwd; }
group() { grep "^$1:" /etc/group; }
before=$(cat /etc/passwd /etc/group /etc/shadow | sort | md5sum)
work=$(mktemp -d); chmod 755 "$work"

# Users
useradd -m -u 4100 -s /bin/bash -c 'Tina One' t1; is "a new user" "$(user t1)" "t1:x:4100:4100:Tina One:/home/t1:/bin/bash"
is "with a group" "$(group t1)" "t1:x:4100:"
is "and a home" "$(stat -c '%U %G %a' /home/t1)" "t1 t1 750"
is "nobody can log in yet" "$(grep ^t1: /etc/shadow | cut -d: -f2)" '!'
useradd t1 2> /dev/null; is "the name is taken" $? 9
useradd -u 4100 t2 2> /dev/null; is "the number is taken" $? 4
useradd -G nothing t2 2> /dev/null; is "no such group" $? 6
useradd -c 'a:b' t2 2> /dev/null; is "a colon would break the file" $? 3
useradd -c $'a\nroot2:x:0:0::/:/bin/sh' t2 2> /dev/null; is "and so would a second line" $? 3
useradd 't 2' 2> /dev/null; is "a bad name" $? 19
is "nobody came of this" "$(user t2)" ""
useradd -M -d "$work/t2" -e 2031-02-03 t2; is "no home" "$(ls "$work")" ""
is "an end" "$(grep ^t2: /etc/shadow | cut -d: -f8)" 22313
useradd -r t3; id=$(id -u t3); is "a user of the system" $((id >= 100 && id < 1000)) 1

# Groups
groupadd -g 4200 tg; groupadd tg 2> /dev/null; is "the group is there" $? 9
groupadd -f tg; is "that is fine with -f" $? 0
groupadd -g 4200 th 2> /dev/null; is "a number that is taken" $? 4
usermod -aG tg t1; usermod -aG sudo t1; is "in two groups" "$(id -Gn t1)" "t1 sudo tg"
usermod -G tg t1; is "only in this one" "$(id -Gn t1)" "t1 tg"
usermod -rG tg t1; is "and in none" "$(id -Gn t1)" t1
gpasswd -a t1 tg > /dev/null; is "'gpasswd' adds" "$(group tg)" "tg:x:4200:t1"
adduser t2 tg > /dev/null; is "'adduser', too" "$(group tg)" "tg:x:4200:t1,t2"
gpasswd -d t2 tg > /dev/null; is "and it takes out" "$(group tg)" "tg:x:4200:t1"
gpasswd -d t2 tg > /dev/null 2>&1; is "who is not there" $? 3
groupmod -n tn tg; is "another name" "$(group tn)" "tn:x:4200:t1"
groupdel t1 2> /dev/null; is "the group of somebody" $? 8

# Passwords
echo 't1:one' | chpasswd; is "a password for scripts" $? 0
gpasswd -a t1 sudo > /dev/null
is "it works" "$(su t1 -c 'echo one | sudo -S id -un' 2> /dev/null)" root
is "and no other" "$(su t1 -c 'echo two | sudo -S id -un' 2> /dev/null)" ""
gpasswd -d t1 sudo > /dev/null
echo 'nobodyhere:x' | chpasswd 2> /dev/null; is "for nobody" $? 1
usermod -L t1; is "a locked one" "$(passwd -S t1 | cut -d' ' -f2)" L
usermod -U t1; is "and open again" "$(passwd -S t1 | cut -d' ' -f2)" P
chage -M 30 -m 2 -W 5 -d 2026-01-01 t1; has "limits" "$(chage -l t1)" "Jan 31, 2026"
chage -d 0 t1; has "a new one is needed" "$(chage -l t1)" "password must be changed"
chage -d "$(date +%F)" -M 99999 -m 0 t1
is "only root and a group see them" "$(stat -c '%U %G %a' /etc/shadow)" "root shadow 640"

# Another group without a new login
is "'sg'" "$(su t1 -c 'sg tn "id -gn"')" tn
is "with the others" "$(su t1 -c 'sg tn "id -Gn"')" "tn t1"
is "'newgrp'" "$(echo 'id -gn; touch '"$work"'/x 2> /dev/null; id -un' | su t1 -c 'newgrp tn')" "tn
t1"
su t1 -c 'sg sudo "id -gn"' > /dev/null 2>&1; is "not in this one" $? 1
su t1 -c 'sg root id' > /dev/null 2>&1; is "and not in this one" $? 1

# Changes
echo hello > /home/t1/file; chown t1:t1 /home/t1/file
usermod -d "$work/new" -m -u 4111 -s /bin/sh -c '' t1; is "another home" "$(user t1)" "t1:x:4111:4100::$work/new:/bin/sh"
is "the files came along" "$(stat -c '%u %g' "$work/new/file") $(ls -d /home/t1 2> /dev/null)" "4111 4100 "
usermod -l t9 t1; is "another name" "$(user t9 | cut -d: -f1,3) $(group tn)" "t9:4111 tn:x:4200:t9"
chsh -s /bin/bash t9; is "another shell" "$(user t9 | cut -d: -f7)" /bin/bash
sleep 30 & true
su t9 -c 'sleep 20' & sleep 0.5; userdel t9 2> /dev/null; is "somebody who works" $? 8
kill %2 2> /dev/null; pkill -KILL -u t9
for i in {1..50}; do pgrep -u t9 > /dev/null || break; sleep 0.1; done
su t2 -s /bin/sh -c 'useradd t7' 2> /dev/null; is "only root may do this" $? 1

# As on Debian
adduser --disabled-password --comment 'Dora' td > /dev/null; is "'adduser'" "$(user td | cut -d: -f1,5-) $(stat -c %U /home/td)" "td:Dora:/home/td:/bin/bash td"
adduser --system --group --no-create-home ts > /dev/null; is "for a service" "$(user ts | cut -d: -f1,7)" "ts:/usr/sbin/nologin"
su ts > /dev/null 2>&1; is "that cannot log in" $? 1
deluser --remove-home td > /dev/null; is "'deluser'" "$(user td)$(ls -d /home/td 2> /dev/null)" ""

# And away
userdel t9 2> /dev/null; is "the files stay" "$(cat "$work/new/file")" hello
userdel -r t2 2> /dev/null; is "nobody is left" "$(user t2)$(group t2)" ""
userdel t2 2> /dev/null; is "a second time" $? 6
userdel root 2> /dev/null; is "never this one" $? 8
userdel t3; userdel ts; groupdel tn; groupdel t1; groupdel nothing 2> /dev/null; is "no such group" $? 6
kill %1 2> /dev/null; rm -rf "$work"
is "all is as before" "$(cat /etc/passwd /etc/group /etc/shadow | sort | md5sum)" "$before"
echo "accounts.sh: $passed passed, $failed failed"
