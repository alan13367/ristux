#!/bin/sh
# Checks the command `linux` with a small system that is made here, of programs that need no
# libraries. Systems from the network are not in this check.
passed=0 failed=0
place=$(mktemp -d /home/linux.XXXXXX) || exit 1
chmod 755 "$place"
cd "$place" || exit 1

# is NAME FOUND EXPECTED
is() {
  if [ "$2" = "$3" ]; then
    passed=$((passed + 1))
  else
    failed=$((failed + 1))
    printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"
  fi
}
has() {
  case $2 in
    *"$3"*) passed=$((passed + 1)) ;;
    *) failed=$((failed + 1)); printf 'FAILED: %s: %s has no %s\n' "$1" "$2" "$3" ;;
  esac
}
as() { su "$1" -c "cd $2 && $3" 2>&1; }

# The system with Firefox is somewhere else meanwhile.
away=/var/lib/linux.away
if [ -d /var/lib/linux ]; then mv /var/lib/linux "$away" || exit 1; fi

useradd -m tux
mkdir -p tree/bin tree/etc tree/home tree/tmp tree/run tree/opt project /home/tux/work /home/tux/.ssh
cp /bin/sh /bin/coreutils tree/bin/
for name in cat ls id pwd echo touch true mkdir; do ln -s coreutils "tree/bin/$name"; done
printf 'NAME=small\nPRETTY_NAME="Small System 7"\n' > tree/etc/os-release
printf 'root:x:0:0:root:/root:/bin/sh\n' > tree/etc/passwd
printf 'root:x:0:\n' > tree/etc/group
ln -s ../run/resolv.conf tree/etc/resolv.conf
mkdir tree/sbin
printf '#!/bin/sh\necho "$@" > /opt/installed\n[ "$3" != none ]\n' > tree/sbin/apk
chmod 755 tree/sbin/apk
mkdir -p tree/usr/bin tree/proc tree/dev
echo "the one that needs name spaces" > tree/usr/bin/bwrap
tar -cf small.tar -C tree .
echo inside > project/file
echo secret > /home/tux/.ssh/key
echo work > /home/tux/work/file
chown -R tux /home/tux project

is "no system" "$(linux list 2>&1)" "There is no system yet. Get one with 'sudo linux add alpine'."
linux run true 2> /dev/null; is "nothing to run in" $? 125
linux add "$place/none" 2> /dev/null; is "a bad name" $? 1
has "unknown" "$(linux add nothing 2>&1)" "nobody knows where to get 'nothing'"
linux add --from=/etc/passwd broken > /dev/null 2>&1; is "no archive" $? 1
is "nothing is left of it" "$(ls -A /var/lib/linux)" ""
has "only root adds" "$(as tux / "linux add --from=$place/small.tar small")" "only root can do this"
has "add" "$(linux add --from=small.tar small)" "Small System 7 is ready."
linux add --from=small.tar small 2> /dev/null; is "twice" $? 1
is "list" "$(linux list)" "* small        Small System 7"

cd project || exit 1
is "its files" "$(linux run cat /etc/os-release | tail -1)" 'PRETTY_NAME="Small System 7"'
linux run sh -c 'exit 7'; is "status" $? 7
linux run no-such-program 2> /dev/null; is "not found" $? 127
is "not those of this one" "$(linux run sh -c 'ls /bin/bash /var/lib/linux 2> /dev/null || echo no')" no
is "the working directory" "$(linux run sh -c 'pwd; cat file; echo new > new')" "$place/project
inside"
is "what it wrote" "$(cat new)" new
is "next to it" "$(linux run sh -c 'cat ../small.tar 2> /dev/null || echo no')" no
is "devices" "$(linux run sh -c 'echo x > /dev/null && echo y')" y
is "processes" "$(linux run sh -c 'cat /proc/$$/comm; true')" sh
is "a new /tmp" "$(linux run sh -c 'echo x > /tmp/x; ls -A /tmp /run')" "/run:

/tmp:
x"
is "servers for names" "$(linux run cat /etc/resolv.conf)" "$(cat /etc/resolv.conf)"
linux run touch /etc/new 2> /dev/null; is "the system stays as it is" $? 1

is "the name of a user" "$(as tux /home/tux/work 'linux run id -un')" tux
is "a sandbox inside" "$(linux run /usr/bin/bwrap --ro-bind / / --proc /proc --dev /dev --tmpfs /opt sh -c 'ls /opt; echo in; touch /x 2> /dev/null || echo no' 2>&1)" "in
no"
useradd -m gnu; is "somebody new" "$(as gnu /home/gnu 'linux run id -un')" gnu; userdel -r gnu
is "the number of the computer" "$(linux run cat /etc/machine-id)" "$(cat /etc/machine-id)"
is "below the home directory" "$(as tux /home/tux/work 'linux run sh -c "pwd; cat file"')" "/home/tux/work
work"
is "but nothing else there" "$(as tux /home/tux/work 'linux run sh -c "cat ~/.ssh/key 2> /dev/null || echo no"')" no
is "its own home" "$(as tux /home/tux/work 'linux run sh -c "echo \$HOME; echo kept > ~/kept"; linux run cat /home/tux/kept')" "/home/tux
kept"
is "not in the real one" "$(ls /home/tux)" work
is "from the home directory" "$(as tux /home/tux 'linux run sh -c "pwd; ls"' | tail -2)" "kept
work"
is "what is given" "$(as tux /home/tux 'linux run -r .ssh cat .ssh/key' | tail -1)" secret
is "a place that it does not have" "$(as tux / 'linux run -r /var/log true' | tail -1)" "sandbox: /var/log: the other system has no place for this"
is "a shell" "$(echo 'echo $0' | linux shell 2> /dev/null | tail -1)" /bin/sh

linux install one two; is "install" "$? $(linux run cat /opt/installed)" "0 add --update-cache one two"
linux install none 2> /dev/null; is "a package that is missing" $? 1
has "only root installs" "$(as tux / 'linux install one')" "sudo linux install one"
linux upgrade; is "upgrade" "$(linux run cat /opt/installed)" "upgrade --update-cache"

# What packages leave there must not lead to files of this system.
echo root:x:0: > "$place/ours"
ln -sf "$place/ours" /var/lib/linux/small/etc/group
linux install one; is "a link to a file" "$? $(cat "$place/ours")" "0 root:x:0:"
rm /var/lib/linux/small/etc/passwd
ln -s "$place/new" /var/lib/linux/small/etc/passwd
linux install one; is "a link to nothing" "$? $(ls "$place/new" 2>&1)" "0 ls: cannot access '$place/new': No such file or directory"

cd "$place" || exit 1
mkdir -p bad/bin ours.d && ln -s "$place/ours.d" bad/etc && tar -cf bad.tar -C bad .
has "a link to a directory" "$(linux add --from=bad.tar bad 2>&1)" "is a link, but has to be a directory"
is "nothing got there" "$(ls -A ours.d)" ""
linux add --from=small.tar other > /dev/null
is "the first stays the usual one" "$(linux list | cut -c1-7)" "  other
* small"
linux use other; is "another one" "$(linux list | cut -c1-7)" "* other
  small"
is "by its name" "$(linux run -s small cat /opt/installed)" "add --update-cache one"
echo n | linux remove small > /dev/null 2>&1; is "not removed" "$? $(ls /var/lib/linux/small/opt)" "1 installed"
linux remove -y other; is "remove" "$(linux list)" "* small        Small System 7"
echo y | linux remove small > /dev/null; is "remove the last" "$(ls -A /var/lib/linux)" ""

rmdir /var/lib/linux && if [ -d "$away" ]; then mv "$away" /var/lib/linux; fi
cd / && rm -r "$place" && userdel -r tux
echo "linux.sh: $passed passed, $failed failed"
