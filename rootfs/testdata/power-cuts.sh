#!/bin/sh
# Work with files for `scripts/power_cuts.py`, which cuts the power at any time in it. The
# name of each file f<number> says what is in it.
mkdir -p /root/cuts && cd /root/cuts || exit 1

cat > one.awk <<'END'
# Creates, changes, moves, and deletes everything all the time.
function fill(file, count, id,  line) {
  for (line = 0; line < count; line++) printf "%08d %08d\n", id, line > file
  close(file)
}
BEGIN {
  srand(seed)
  for (i = 0; i < 700; i++) {
    dir = "d" int(rand() * 12); r = rand()
    if (r < 0.10) system("mkdir -p " dir "/e" i)
    if (r < 0.55) { system("mkdir -p " dir); fill(dir "/f" i, int(rand() * rand() * 4000), i) }
    else if (r < 0.70) system("rm -f " dir "/f*[0-4]")
    else if (r < 0.75) system("rm -rf " dir)
    else if (r < 0.80) system("mv " dir " g" i " 2>/dev/null")
    else if (r < 0.85) system("ln one.awk " dir "/l" i " 2>/dev/null; ln -s x " dir "/s" i " 2>/dev/null")
    else if (r < 0.90) system("for f in " dir "/f*; do truncate -s \"<5000\" $f; break; done 2>/dev/null")
    else if (r < 0.95) system("sync")
    else if (r < 0.97) system("dd if=/dev/zero of=big bs=64k count=" int(rand() * 300) " 2>/dev/null")
    else system("rm -f big")
  }
}
END

cat > two.awk <<'END'
# Only adds files, so that many transactions stay in the journal.
BEGIN {
  for (i = 0; i < 1500; i++) {
    dir = "d" int(i / 40); file = dir "/f" i
    if (i % 40 == 0) system("mkdir " dir)
    for (line = 0; line < i % 97 * 7; line++) printf "%08d %08d\n", i, line > file
    close(file)
    if (i % 9 == 0) system("sync")
    if (i % 31 == 0) system("mv " file " " dir "/g" i)
  }
}
END

case $1 in
  1)
    for seed in 1 2 3; do
      (mkdir $seed && cd $seed && ln ../one.awk . && awk -v seed=$seed -f one.awk) &
    done
    wait
    ;;
  *) awk -f two.awk ;;
esac
echo "power_cut_work: done"
