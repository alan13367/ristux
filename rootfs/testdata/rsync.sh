#!/bin/bash
# Checks 'rsync': copies here, and between two sides that talk through a pipe as they do with SSH.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "${2:0:600}" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %q in %q\n' "$1" "$3" "${2:0:600}" ;; esac }
# Everything about the files in a directory.
tree() { (cd "$1" && find . -printf '%p %y %m %U %G %T@ %l %n ' \( -type d -printf '\n' -o -printf '%s\n' \) | sort); }
same() { diff <(tree src) <(tree "$1") > diff && diff -r --exclude=pipe src "$1" > diff && echo same || head -n 5 diff; }

begin=$SECONDS work=/tmp/rsync_check; rm -rf $work; mkdir $work; cd $work; umask 022
printf '#!/bin/bash\nshift\nexec bash -c "$*"\n' > shell; chmod +x shell
export RSYNC_RSH=$work/shell
mkdir -p src/deep/er src/.hidden; seq 100000 > src/big; echo hi > 'src/deep/a b'; : > src/deep/er/empty
head -c 700000 /dev/urandom > src/random; ln -s deep/er src/link; ln src/big src/deep/again; mkfifo src/pipe
echo x > src/x.o; echo h > src/.hidden/h; chmod 750 src/deep; chmod 4711 src/x.o; chown 1:2 src/random; chown -h 3:4 src/link
find src -depth -exec touch -h -d '2020-02-02 02:02:02' {} +

is "a copy" "$(rsync -aH src/ one; same one)" same
is "nothing changes" "$(rsync -aHi src/ one)" ""
is "the directory itself" "$(rsync -a src two; ls two; rsync -r --exclude='*' src/ three; ls -A three)" src
is "names" "$(rsync -av --exclude=big --exclude=deep/again src/ names | grep -v '^$\|bytes\|^total')" "sending incremental file list
created directory names
./
link -> deep/er
pipe
random
x.o
.hidden/
.hidden/h
deep/
deep/a b
deep/er/
deep/er/empty"
echo 1 > one/x.o; rm one/link; mkdir -p one/gone/deep; touch one/gone/deep/file; chmod 700 one/deep/er
is "a try" "$(rsync -aHin --delete src/ one | sort; ls one/gone)" "*deleting   gone/
*deleting   gone/deep/
*deleting   gone/deep/file
.d...p..... deep/er/
.d..t...... ./
>f..t...... x.o
cL+++++++++ link -> deep/er
deep"
is "it is repaired" "$(rsync -aH --delete src/ one; same one)" same
for mode in before during delay after excluded; do
    touch one/gone.o one/other
    is "delete-$mode" "$(rsync -a --delete-$mode --exclude='*.o' src/ one; ls one | grep 'gone\|other\|\.o' | tr '\n' ' ')" \
        "$([ $mode = excluded ] || echo 'gone.o x.o ')"
done
rm -rf one; rsync -a src/ one; touch one/{1,2,3}
is "too many" "$(rsync -a --delete --max-delete=2 src/ one 2>&1; echo $?; ls one | grep -c '^[123]')" \
    "Deletions stopped due to --max-delete limit (1 skipped)
rsync error: the --max-delete limit stopped deletions (code 25)
25
1"

# Two sides
for how in "" -z "-z --new-compress" "--no-whole-file" "-s" "--inplace" "--delay-updates" "--append-verify" -c; do
    rm -rf up down
    is "to the other side $how" "$(rsync -aH $how src/ here:$work/up; same up)" same
    is "from the other side $how" "$(rsync -aH $how here:$work/src/ down; same down)" same
    if [ "$how" != --append-verify ]; then
        (seq 50000; echo between; seq 50001 90000) > up/big; cp up/big down/big; echo x > up/x.o; touch up/new
        is "changes there $how" "$(rsync -aH --delete $how src/ here:$work/up; same up)" same
        is "changes here $how" "$(rsync -aH $how here:$work/src/ down; same down)" same
    fi
done
(seq 50000; echo between; seq 50001 100000) > changed
numbers=$(rsync --stats --no-whole-file changed here:$work/src/big -n; cp src/big old; rsync --stats changed here:$work/old)
has "only what is new" "$numbers" "Matched data: 588,"
is "it is right" "$(cmp old changed && echo same)" same
head -c 300000 changed > part
is "the end is missing" "$(rsync --append --stats changed here:$work/part | grep Literal; cmp part changed)" \
    "Literal data: 288,903 bytes"
is "patterns there" "$(rsync -r "here:$work/src/deep/*" some; ls some | tr '\n' ' ')" "a b again er "
is "a name with a space" "$(rsync src/x.o "here:$work/some/x y"; ls some | grep x)" "x y"
is "a list" "$(rsync --list-only here:$work/src/deep/ | cut -c1-10,47-)" "drwxr-x---.
-rw-r--r--a b
-rw-r--r--again
drwxr-xr-xer"

# What takes part
is "some kinds" "$(rsync -am --include='*/' --include='a*' --exclude='*' src/ kinds; cd kinds; find . -type f | sort)" "./deep/a b
./deep/again"
printf 'deep/a b\nx.o\n' > list
is "from a list" "$(rsync -a --files-from=list here:$work/src listed; cd listed; find . -type f | sort)" "./deep/a b
./x.o"
is "whole paths" "$(rsync -aR src/./deep/er whole; cd whole; find . | sort | tr '\n' ' ')" ". ./deep ./deep/er ./deep/er/empty "
is "sizes" "$(rsync -a --max-size=10 src/ small; ls small | tr '\n' ' ')" "deep link pipe x.o "
echo old > src/new; touch -d 2020-01-01 src/new; echo newer > small/new
is "newer ones stay" "$(rsync -au src/ small; cat small/new)" newer
is "backups" "$(rsync -ab --suffix=.old src/new small/; cat small/new small/new.old)" "old
newer"
is "other directories" "$(rsync -a --link-dest=../one src/ linked; stat -c %h linked/random; rsync -a --compare-dest=../one src/ fewer; cd fewer; find . -type f)" "2
./new"
is "permissions" "$(rsync -r --chmod=D700,F600 --chown=5:6 src/deep mode; stat -c '%a %u %g' mode/deep 'mode/deep/a b')" "700 5 6
600 5 6"
is "links to files" "$(rsync -rL src/link/ target; ls target; rsync -rl --safe-links src/link target; ls -l target | grep -c '^l')" "empty
1"
is "sources go" "$(cp -a src away; rsync -a --remove-source-files away/ gone; find away -type f | wc -l; ls gone | wc -l)" "0
7"

# What goes wrong
has "nothing there" "$(rsync -a nothing one 2>&1; echo $?)" "No such file or directory (2)
rsync error: some files/attrs were not transferred (see previous errors) (code 23)
23"
has "an unknown option" "$(rsync --what a b 2>&1; echo $?)" "rsync: --what: unknown option"
has "two hosts" "$(rsync a:b c:d 2>&1; echo $?)" "cannot both be remote"
has "no program there" "$(rsync --rsync-path=nothing here:x . 2>&1; echo $?)" "rsync error: remote command not found (code 127)
127"
is "a place without rights" "$(chmod 755 $work; chmod 711 src; chmod 600 src/big; su -s /bin/bash nobody -c "cd $work; rsync src/new one/ 2>&1; echo \$?" | tail -n 1)" 23
dd if=/dev/zero of=large bs=1M count=20 2> /dev/null
timeout -s INT 1 rsync --bwlimit=2m large here:$work/kept 2> /dev/null; status=$?
is "a stopped one leaves nothing" "$status $(ls -A | grep -c kept)" "124 0"
timeout -s INT 1 rsync --partial --bwlimit=2m large here:$work/kept 2> /dev/null; sleep 0.3
is "unless it should" "$(ls -A | grep kept; rsync --partial large here:$work/kept; cmp large kept && echo same)" "kept
same"
cd /; rm -rf $work
echo "rsync.sh: $passed passed, $failed failed, $((SECONDS - begin)) s"
[ $failed = 0 ]
