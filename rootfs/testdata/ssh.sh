#!/bin/bash
# Checks 'ssh', 'sshd', 'scp', 'sftp', 'ssh-keygen', and the programs around them.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "${2:0:600}" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %q in %q\n' "$1" "$3" "${2:0:600}" ;; esac }
until_is() {
    local what=$1 wanted=$2 text; shift 2
    for _ in $(seq 80); do text=$("$@" 2>&1); [ "$text" = "$wanted" ] && break; sleep 0.1; done
    is "$what" "$text" "$wanted"
}
work=/tmp/ssh_check
rm -rf $work; mkdir -p $work; cd $work
export HOME=$work/home; mkdir -m 700 $HOME
here=alice@127.0.0.1

# Keys
is "a key" "$(ssh-keygen -q -t ed25519 -N '' -C 'me@here' -f $work/key; echo $?; stat -c %a key key.pub | tr '\n' ' ')" "0
600 644 "
is "the public part" "$(ssh-keygen -y -f key)" "$(cat key.pub)"
has "its fingerprint" "$(ssh-keygen -l -f key)" "256 SHA256:"
ssh-keygen -q -N secret -f locked
is "a password" "$(ssh-keygen -y -P secret -f locked)" "$(cat locked.pub)"
has "a wrong password" "$(ssh-keygen -y -P wrong -f locked 2>&1)" "incorrect passphrase"
ssh-keygen -p -P secret -N '' -f locked > /dev/null
is "no password any more" "$(ssh-keygen -y -f locked)" "$(cat locked.pub)"
has "other kinds" "$(ssh-keygen -q -t rsa -N '' -f no 2>&1)" "use -t ed25519"

# The server
rm -f /etc/ssh/ssh_host_*
is "it is off" "$(systemctl is-enabled ssh; systemctl is-active ssh)" "disabled
inactive"
systemctl start ssh
is "it runs" "$(systemctl is-active sshd; stat -c %a /etc/ssh/ssh_host_ed25519_key)" "active
600"
has "the key of the computer" "$(ssh-keyscan -t ed25519 127.0.0.1 2>/dev/null)" "$(cut -d' ' -f1,2 /etc/ssh/ssh_host_ed25519_key.pub)"
has "bad settings" "$(sshd -t -o 'Match User x' 2>&1; echo "$?")" "match is not supported on Ristux
1"

# Who may come in
is "an unknown computer" "$(ssh -o BatchMode=yes $here true 2>&1; echo $?)" "Host key verification failed.
255"
mkdir -p /home/alice/.ssh; cat key.pub > /home/alice/.ssh/authorized_keys
chown -R alice:alice /home/alice/.ssh; chmod 700 /home/alice/.ssh; chmod 600 /home/alice/.ssh/authorized_keys
export SSH="-o BatchMode=yes -o StrictHostKeyChecking=accept-new -i $work/key"
is "in with a key" "$(ssh $SSH $here 'id -un; pwd; echo $SHELL $USER $HOME' 2>/dev/null)" "alice
/home/alice
/bin/bash alice /home/alice"
is "it is known now" "$(ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -i key $here echo yes 2>&1)" yes
has "the journal" "$(journalctl --no-pager -o cat -u ssh)" "Accepted publickey for alice from 127.0.0.1 port"
no="Permission denied (publickey,password)."
is "another key" "$(ssh $SSH -i locked -o IdentityFile=none -F none $here true 2>&1 | tail -1)" "$(ssh $SSH -F none $here true 2>&1 | tail -1)"
one="-F none -o BatchMode=yes -o StrictHostKeyChecking=yes"
is "a key that nobody knows" "$(ssh $one -i locked $here true 2>&1; echo $?)" "$here: $no
255"
is "nobody" "$(ssh $one -i key nobody@127.0.0.1 true 2>&1)" "nobody@127.0.0.1: $no"
is "users without a shell" "$(ssh $one -i key models@127.0.0.1 true 2>&1)" "models@127.0.0.1: $no"
chmod 666 /home/alice/.ssh/authorized_keys
is "others can write the file" "$(ssh $one -i key $here true 2>&1)" "$here: $no"
chmod 600 /home/alice/.ssh/authorized_keys
chmod 644 key
has "a key that others can read" "$(ssh $one -i key $here true 2>&1)" "This private key will be ignored."
chmod 600 key

# Passwords, without a terminal, so that a program gives them
printf 'good-password\ngood-password\n' | passwd alice > /dev/null 2>&1
printf '#!/bin/sh\ncat %s/word\n' $work > ask; chmod 755 ask
with_password() {
    echo "$1" > word
    SSH_ASKPASS=$work/ask setsid -w ssh -F none -o StrictHostKeyChecking=yes -o PubkeyAuthentication=no -o NumberOfPasswordPrompts=1 "${2:-$here}" 'echo in' 2>&1
}
is "a password opens it" "$(with_password good-password)" in
is "a wrong one does not" "$(with_password bad)" "$here: $no"
is "an empty one does not" "$(with_password '')" "$here: $no"
is "root only has keys" "$(with_password '' root@127.0.0.1)" "root@127.0.0.1: $no"

# Programs
ssh() { command ssh $SSH "$@"; }
is "the status" "$(ssh $here 'echo out; echo err >&2; exit 7' 2>/dev/null; echo $?)" "out
7"
is "errors" "$(ssh $here 'echo err >&2' 2>&1 >/dev/null)" err
is "a signal" "$(ssh $here 'kill -TERM $$'; echo $?)" 143
is "input" "$(printf 'a\nb\n' | ssh $here 'wc -l')" 2
is "no input" "$(echo x | (ssh -n $here cat; cat))" x
head -c 20000000 /dev/urandom > big
is "20 MB both ways" "$(ssh $here cat < big | cmp - big && echo same)" same
is "a reader that leaves" "$(ssh $here yes | head -1)" y
is "a terminal" "$(ssh -tt $here 'tty | sed s/[0-9]*$//; echo $TERM' < /dev/null 2>/dev/null | tr -d '\r')" "/dev/pts/
$TERM"
is "no terminal" "$(ssh $here tty)" "not a tty"
is "the first shell" "$(echo 'echo $0' | ssh $here 2>/dev/null)" "-bash"
is "the environment" "$(LANG=xx OTHER=y ssh -o SendEnv=OTHER $here 'echo "$LANG.$OTHER.${SSH_CONNECTION%% *}"')" "xx..127.0.0.1"
is "two at once" "$(ssh $here 'sleep 1; echo a' & ssh $here 'echo b'; wait)" "b
a"

# It goes on without the connection
ssh $here 'nohup sh -c "sleep 2; echo done > /home/alice/went-on" > /dev/null 2>&1 &'
rm -f /home/alice/went-on
until_is "it goes on" done cat /home/alice/went-on
rm -f /home/alice/went-on /home/alice/record
command ssh $SSH -tt $here 'tmux new-session -d -s job "sandbox run --record=record --write . -- sh -c \"sleep 3; echo done > went-on\""; sleep 100' > /dev/null 2>&1 < /dev/null &
sleep 1.5; kill -9 $!; wait $! 2>/dev/null
until_is "a task goes on after the connection is cut" done cat /home/alice/went-on
until_is "its record is complete" yes sh -c "grep -q went-on /home/alice/record && echo yes"

# Forwarding
command ssh $SSH -N -o ExitOnForwardFailure=yes -L 7001:127.0.0.1:22 -D 7002 -R 7003:127.0.0.1:22 $here & tunnel=$!
until_is "from here" "in" command ssh $SSH -o HostKeyAlias=127.0.0.1 -p 7001 $here echo in
is "from there" "$(ssh -o HostKeyAlias=127.0.0.1 -p 7003 $here echo in)" in
socks() {
    exec 5<>/dev/tcp/127.0.0.1/7002
    printf '\5\1\0' >&5; head -c 2 <&5 | od -An -tx1
    printf '\5\1\0\1\177\0\0\1\0\26' >&5; head -c 10 <&5 | od -An -tx1
    head -c 7 <&5; exec 5>&-
}
is "SOCKS" "$(socks)" " 05 00
 05 00 00 01 00 00 00 00 00 00
SSH-2.0"
kill $tunnel; wait $tunnel 2>/dev/null
is "through another one" "$(ssh -o "ProxyCommand=ssh $SSH -W %h:%p $here" $here echo through)" through
has "a port that nobody has" "$(ssh -W 127.0.0.1:1 $here 2>&1)" "stdio forwarding failed: Connection refused"

# Keys in memory
eval "$(ssh-agent)" > /dev/null; agent="-F none -o BatchMode=yes -o StrictHostKeyChecking=yes -o IdentityFile=none"
is "an agent" "$(stat -c '%a %F' "$SSH_AUTH_SOCK" "$(dirname "$SSH_AUTH_SOCK")"; ssh-add -l; echo $?)" "600 socket
700 directory
The agent has no identities.
1"
is "a key for it" "$(ssh-add key 2>&1; ssh-add -L)" "Identity added: key (me@here)
$(cat key.pub)"
is "it opens the server" "$(command ssh $agent $here echo in 2>&1)" in
is "and only it" "$(command ssh $agent -o IdentityAgent=none $here true 2>&1)" "$here: $no"
is "the key at the other side" "$(command ssh $agent -A $here 'ssh-add -L; ssh -o StrictHostKeyChecking=accept-new 127.0.0.1 echo two 2> /dev/null')" "$(cat key.pub)
two"
command ssh $agent -A $here 'echo $SSH_AUTH_SOCK; stat -c "%U %a" $SSH_AUTH_SOCK; sleep 3' > forwarded &
for i in {1..50}; do [ "$(wc -l < forwarded)" = 2 ] && break; sleep 0.05; done
socket=$(head -n 1 forwarded)
is "nobody else can use it" "$(tail -n 1 forwarded; SSH_AUTH_SOCK=$socket ssh-add -l | grep -c 256; su nobody -s /bin/sh -c "id -un; SSH_AUTH_SOCK=$socket ssh-add -l 2>&1 | grep -c 256")" "alice 600
1
nobody
0"
wait $!
is "it is gone afterwards" "$(ls /run/sshd-agents)" ""
is "nothing without -A" "$(command ssh $agent $here 'ssh-add -l' 2>&1; echo $?)" "Could not open a connection to your authentication agent.
2"
chmod 755 "$(dirname "$SSH_AUTH_SOCK")"; chmod 666 "$SSH_AUTH_SOCK"
has "other users get nothing" "$(su nobody -s /bin/sh -c 'ssh-add -l' 2>&1)" "error fetching identities"
ssh-add -q -t 1 locked 2> /dev/null; is "for a second" "$(ssh-add -l | wc -l; sleep 1.2; ssh-add -l | wc -l)" "2
1"
is "with a question that nobody answers" "$(ssh-add -qc key; ssh-add -T key.pub 2>&1; echo $?)" "Agent signature failed for key.pub: agent refused operation
1"
is "it ends" "$(ssh-agent -k; sleep 0.2; ls "$SSH_AUTH_SOCK" 2>&1 | grep -c 'No such')" "unset SSH_AUTH_SOCK;
unset SSH_AGENT_PID;
echo Agent pid $SSH_AGENT_PID killed;
1"
unset SSH_AUTH_SOCK SSH_AGENT_PID
is "for one command" "$(ssh-agent sh -c 'ssh-add -q key; ssh-add -l | wc -l; echo $SSH_AGENT_PID > agent'; sleep 0.3; kill -0 "$(cat agent)" 2>/dev/null; echo $?)" "1
1"

# What a key may do
{ printf 'command="echo only $SSH_ORIGINAL_COMMAND",restrict '; cat key.pub; } > /home/alice/.ssh/authorized_keys
is "one command" "$(ssh $here ls -l)" "only ls -l"
has "no terminal then" "$(ssh -tt $here < /dev/null 2>&1)" "request failed"
has "no forwarding then" "$(ssh -W 127.0.0.1:22 $here 2>&1)" "administratively prohibited"
cat key.pub > /home/alice/.ssh/authorized_keys
is "copy-id finds it" "$(ssh-copy-id -i key $here 2>&1 | tail -1)" "ssh-copy-id: WARNING: The key already exists on the remote system."

# Files
mkdir -p tree/deep; echo one > tree/a; echo two > "tree/deep/b c"; chmod 750 tree/deep; touch -d '2020-01-02 03:04:05' tree/a
ln -s a tree/link
is "a file there" "$(scp $SSH -q big $here:; echo $?; cmp big /home/alice/big && echo same)" "0
same"
is "and back" "$(scp $SSH -q $here:big back; cmp big back && echo same)" same
is "a directory" "$(scp $SSH -rpq tree $here:copy; cd /home/alice/copy; cat a 'deep/b c' link; stat -c %a deep; date -r a +%F)" "one
two
one
750
2020-01-02"
is "patterns" "$(mkdir some; scp $SSH -q "$here:copy/[a]" "$here:copy/l*" some; scp $SSH -q "$here:copy/?" some; ls some | tr '\n' ' ')" "a link "
has "a missing file" "$(scp $SSH -q $here:nothing . 2>&1; echo $?)" "No such file or directory
1"
has "a directory without -r" "$(scp $SSH -q $here:copy . 2>&1; echo $?)" "not a regular file
1"
has "a place without rights" "$(scp $SSH -q tree/a $here:/etc/x 2>&1; echo $?)" "Permission denied
1"
is "rsync there and back" "$(rsync -a -e "ssh $SSH" tree $here:synced; rsync -az -e "ssh $SSH" $here:synced/tree/ synced; diff -r tree synced && stat -c %a synced/deep)" 750
mkfifo answers; mkdir old
is "older clients" "$(scp -rpf tree < answers | scp -rpt old > answers; echo $?; diff -r tree old/tree && stat -c %a old/tree/deep; date -r old/tree/a +%F)" "0
750
2020-01-02"
cat > batch <<'END'
cd copy
mkdir new
put big new/big
rename new/big new/other
chmod 600 new/other
ls -1 new
get new/other fetched
rm new/other
rmdir new
END
out=$(sftp $SSH -q -b batch $here 2>&1); is "sftp" "$?" 0
has "its list" "$out" "
other
"
is "its files" "$(cmp big fetched && echo same; ls /home/alice/copy | tr '\n' ' ')" "same
a deep link "
is "sftp stops at an error" "$(printf 'cd nothing\nmkdir made\n' | sftp $SSH -b - $here > /dev/null 2>&1; echo $?; ls -d /home/alice/made 2>&1 | grep -c 'No such')" "1
1"

# The server is somebody else now
rm /etc/ssh/ssh_host_*; ssh-keygen -A > /dev/null; systemctl restart ssh
out=$(ssh $here true 2>&1); is "another computer" "$?" 255
has "a warning" "$out" "REMOTE HOST IDENTIFICATION HAS CHANGED"
has "forget it" "$(ssh-keygen -R 127.0.0.1)" "updated."
is "meet it again" "$(ssh $here echo in 2>/dev/null)" in
command ssh $SSH -n $here 'echo $$ > pid; exec sleep 98' & stays=$!
sleep 1; systemctl stop ssh
is "nobody new gets in" "$(ssh $here true 2>&1)" "ssh: connect to host 127.0.0.1 port 22: Connection refused"
is "whoever is in stays" "$(ps -p "$(cat /home/alice/pid)" -o comm= )" sleep
kill "$(cat /home/alice/pid)"; wait $stays 2>/dev/null
until_is "no process is left" "" pgrep -a -f "sshd --"
is "nothing went wrong" "$(journalctl --no-pager -o cat -u ssh | grep -i 'error\|panic\|protocol')" ""

cd /; rm -rf $work /home/alice/{copy,big,pid,.ssh,went-on,record}
echo "ssh.sh: $passed passed, $failed failed"
[ $failed -eq 0 ]
