#!/bin/bash
# Checks 'ufw' and the firewall. The host sends what arrives at its port $1, for TCP and UDP, to
# port 8081 of this computer, so that the network card brings what this computer sends there.
port=$1 passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:400}" ;; esac }
# Whether somebody outside reaches a server here.
reached() {
    echo "let in" | nc -l -p 8081 > /dev/null 2>&1 & server=$!
    sleep 0.3
    answer=$(nc -w 2 10.0.2.2 "$port" < /dev/null 2>/dev/null)
    kill "$server" 2>/dev/null; wait "$server" 2>/dev/null
    [ "$answer" = "let in" ] && echo yes || echo no
}

has "on from the start" "$(ufw status)" "Status: active"
has "SSH is the only exception" "$(ufw status verbose)" "22/tcp                     ALLOW IN    Anywhere                   # SSH"
is "one rule" "$(ufw status | grep -c ALLOW)" 1
is "nobody gets in" "$(reached)" no
has "it tells whom it has refused" "$(ufw status verbose)" ":8081 on eth0"
echo hello | nc -l -p 8082 > /dev/null & server=$!
sleep 0.3
is "but it stays usable from here" "$(nc -w 2 127.0.0.1 8082 < /dev/null)" hello
kill "$server" 2>/dev/null; wait "$server" 2>/dev/null
has "names are looked up" "$(getent hosts localhost; ping -c 1 10.0.2.2)" "1 received"

is "a rule" "$(ufw allow 8081/tcp comment 'my server')" "Rule added"
is "the same again" "$(ufw allow 8081/tcp)" "Skipping adding existing rule"
is "everybody gets in" "$(reached)" yes
is "no" "$(ufw reject 8081/tcp)" "Rule updated"
is "nobody again" "$(reached)" no
is "a network" "$(ufw insert 1 allow from 10.0.2.0/24 to any port 8081 proto tcp)" "Rule inserted"
is "only this one" "$(reached)" yes
is "another one" "$(ufw insert 1 deny in on eth0 from 10.0.2.2)" "Rule inserted"
is "the first rule decides" "$(reached)" no
is "delete by number" "$(ufw --force delete 1)" "Rule deleted"
is "delete by rule" "$(ufw delete reject 8081/tcp)" "Rule deleted"
is "nothing to delete" "$(ufw delete allow 9999)" "Could not delete non-existent rule"
has "numbers" "$(ufw status numbered)" "[ 1] 8081/tcp                   ALLOW IN    10.0.2.0/24"
has "as commands" "$(ufw show added)" "ufw allow from 10.0.2.0/24 to any port 8081 proto tcp"
is "in the file" "$(grep -c '^allow tcp 8081 from 10.0.2.0/24$' /etc/ufw/rules)" 1

is "several ports" "$(ufw allow 80,443,5000:5010/tcp)" "Rule added"
is "a service" "$(ufw allow http)" "Rule added"
is "a profile" "$(ufw allow OpenSSH)" "Skipping adding existing rule"
is "no such service" "$(ufw allow nonsense 2>&1; echo $?)" "ERROR: Could not find a profile matching 'nonsense'
1"
is "a bad port" "$(ufw allow 70000 2>&1)" "ERROR: Bad port"
is "a place that does not exist" "$(ufw insert 99 allow 1234 2>&1)" "ERROR: Invalid position '99'"
is "only for root" "$(su alice -c 'ufw allow 1; echo $?' 2>&1)" "ERROR: You need to be root to run this script
1"
has "all can look" "$(su alice -c 'ufw status' 2>&1)" "Status: active"

is "no default" "$(ufw default allow incoming | head -n 1)" "Default incoming policy changed to 'allow'"
is "a usual script" "$(ufw default deny incoming | head -n 1; ufw default allow outgoing)" "Default incoming policy changed to 'deny'
Default outgoing policy changed to 'allow'"
is "off" "$(ufw disable)" "Firewall stopped and disabled on system startup"
is "it is off" "$(ufw status)" "Status: inactive"
is "rules wait" "$(ufw allow 7777/udp)" "Rules updated"
is "on" "$(ufw enable)" "Firewall is active and enabled on system startup"
has "with all rules" "$(ufw status)" "7777/udp                   ALLOW       Anywhere"

# Mistakes in the file do not open the computer.
cp /etc/ufw/rules /tmp/rules
echo "allow nonsense" >> /etc/ufw/rules
has "a mistake" "$(ufw init 2>&1)" "is wrong: allow nonsense"
is "nobody gets in then" "$(reached)" no
mv /tmp/rules /etc/ufw/rules
ufw init; is "corrected" "$(reached)" yes
is "as in the beginning" "$(ufw --force reset; ufw status | grep -c ALLOW)" 1

echo "firewall.sh: $passed passed, $failed failed"
