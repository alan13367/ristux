#!/bin/sh
# Checks what lists of outputs cannot say about `git`: many files at once, and files that change right
# after they were read.
passed=0 failed=0
place=$(mktemp -d /tmp/git.XXXXXX)
export HOME=$place/home; mkdir "$HOME"
git config --global user.name Somebody; git config --global user.email somebody@example.com

# is NAME FOUND EXPECTED
is() {
  if [ "$2" = "$3" ]; then
    passed=$((passed + 1))
  else
    failed=$((failed + 1))
    printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"
  fi
}

# Every file has another content, some are empty or the same, and one is too large to wait for others.
mkdir "$place/many"; cd "$place/many" || exit 1; git init -q
for a in 0 1 2 3; do
  mkdir -p "$a/in"
  for b in 0 1 2 3 4 5 6 7 8 9; do
    for c in 0 1 2 3 4 5 6 7 8 9; do echo "file $a$b$c" > "$a/in/$b$c"; done
  done
done
: > empty; : > "$place/many/0/empty"; echo same > 1/same; echo same > 2/same
head -c 700000 /dev/urandom > large; ln -s large link; printf '#!/bin/sh\n' > program; chmod +x program
git add -A; is "add" $? 0
is "all files" "$(git ls-files | wc -l | tr -d ' ')" 407
is "the objects" "$(git count-objects | cut -d' ' -f1)" 405
is "no files are left" "$(find .git/objects -name 'tmp*')" ""
git commit -qm one; git fsck > "$place/fsck" 2>&1; is "fsck" $? 0
is "nothing changed" "$(git status --short)" ""
rm -rf [0-3] large link program empty; git checkout -q -- .
is "as before" "$(git status --short; cat 3/in/99; cat 2/same; readlink link; test -x program && echo runs)" "file 399
same
large
runs"
is "permissions" "$(find .git/objects -type f ! -perm 444 | head -n 1)" ""

# A content of the same length in the same moment has to be noticed.
mkdir "$place/fast"; cd "$place/fast" || exit 1; git init -q
missed=0
for round in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  echo "a$round" > file; git add file; echo "b$round" > file
  git diff --quiet && missed=$((missed + 1))
  git commit -qam "$round"; echo "c$round" > file
  git diff --quiet && missed=$((missed + 1))
  git checkout -q file; echo "d$round" > file
  git diff --quiet && missed=$((missed + 1))
  git add file; echo "e$round" > file; git add file
  is "the last one is added" "$(git show :file)" "e$round"
done
is "changes that git has missed" "$missed" 0

# What cannot be written is not in the index.
mkdir "$place/full"; cd "$place/full" || exit 1; git init -q
for name in 0 1 2 3 4 5 6 7 8 9; do for more in 0 1 2 3 4 5 6 7 8 9; do echo "$name$more" > "$name$more"; done; done
rmdir .git/objects/*; mv .git/objects "$place/away"; mkdir .git/objects; mount -t tmpfs -o size=64k none .git/objects 2> "$place/error"
if [ $? = 0 ]; then
  git add -A 2> "$place/error"; is "add without space" $? 128
  is "what it says" "$(grep -c 'No space left on device' "$place/error")" 1
  is "nothing was added" "$(git ls-files | wc -l | tr -d ' ')" 0
  umount .git/objects
fi
cd /; rm -rf "$place"
echo "git.sh: $passed passed, $failed failed"
