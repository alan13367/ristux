#!/bin/bash
# Checks encrypted disks. encryption_check DISK [LINUX] destroys what is on the first disk, which
# has at least 100 MiB. LINUX is one that the cryptsetup of Linux has made, with the passphrase
# "linux", 4096 bytes in a sector, and "inner-data" at the start.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
# try PASSPHRASES COMMAND... shows the exit code, and what the command says.
try() { local input=$1; shift; printf "$input" | "$@" > /tmp/encryption.out 2>&1; echo $?; }
said() { cat /tmp/encryption.out; }
# Writes parts of all sizes at many places, and the same to a file.
scatter() {
    head -c 8M /dev/urandom > /tmp/pieces
    dd if=/tmp/pieces of=$1 bs=1M conv=notrunc 2> /dev/null
    local round place size
    for round in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
        place=$((RANDOM * 199 % 8000000)) size=$((RANDOM * 7 + 1))
        head -c $size /dev/urandom > /tmp/piece
        dd if=/tmp/piece of=$1 bs=$size seek=$place oflag=seek_bytes conv=notrunc 2> /dev/null
        dd if=/tmp/piece of=/tmp/pieces bs=$size seek=$place oflag=seek_bytes conv=notrunc 2> /dev/null
    done
}
# Compares them. The device has to be opened again before, so that nothing comes from the cache.
compare() { head -c $(stat -c %s /tmp/pieces) $1 | cmp - /tmp/pieces && echo same; }
disk=/dev/$1 at=/tmp/encrypted quick="--iter-time 50"
mkdir -p $at

dd if=/dev/zero of=$disk bs=1M count=20 2> /dev/null
is "not encrypted" "$(try '' cryptsetup isLuks $disk)" 1
is "nothing to open" "$(try 'x\n' cryptsetup open $disk secret)" 1
is "why" "$(said)" "Device $disk is not a valid LUKS device."
is "no passphrase" "$(try '\n' cryptsetup luksFormat $quick $disk)" 2
is "format" "$(try 'first one\n' cryptsetup luksFormat $quick --label Box $disk)" 0
is "encrypted" "$(try '' cryptsetup isLuks $disk)" 0
has "blkid" "$(blkid $disk)" 'TYPE="crypto_LUKS"'
uuid=$(cryptsetup luksUUID $disk)
has "its number" "$(blkid $disk)" "UUID=\"$uuid\""
has "dump" "$(cryptsetup luksDump $disk)" "cipher: aes-xts-plain64"
is "a wrong passphrase" "$(try 'first\n' cryptsetup open $disk secret)" 2
is "its message" "$(said)" "No key available with this passphrase."
is "no device yet" "$(try '' cryptsetup status secret)" 4
is "open" "$(try 'first one\n' cryptsetup open $disk secret)" 0
has "status" "$(cryptsetup status secret)" "/dev/mapper/secret is active."
name=$(readlink /dev/mapper/secret); name=${name##*/}
is "twice" "$(try 'first one\n' cryptsetup open $disk secret)" 5
is "with another name" "$(try 'first one\n' cryptsetup open $disk other)" 5
is "format what is open" "$(try 'x\n' cryptsetup luksFormat $quick $disk)" 5
has "mkfs what is open" "$(mkfs.ext2 $disk 2>&1)" "$disk is in use"
is "mount what is open" "$(try '' mount -t ext2 $disk $at)" 32
has "lsblk" "$(lsblk -no TYPE /dev/$name)" crypt
scatter /dev/$name
is "close it" "$(try '' cryptsetup close secret)" 0
is "and open it" "$(try 'first one\n' cryptsetup open $disk secret)" 0
is "what was written" "$(compare /dev/mapper/secret)" same

# A volume in it
is "mkfs" "$(try '' mkfs.ext3 -q -L Inside /dev/mapper/secret)" 0
is "mount" "$(try '' mount /dev/mapper/secret $at)" 0
cp -r /etc $at/etc && seq 1 300000 > $at/numbers
sum=$(sha256sum < $at/numbers)
is "close what is mounted" "$(try '' cryptsetup close secret)" 5
is "umount" "$(try '' umount $at)" 0
is "close" "$(try '' cryptsetup close secret)" 0
is "gone" "$(ls /dev/$name /dev/mapper/secret 2> /dev/null)" ""
is "close again" "$(try '' cryptsetup close secret)" 4
sync
is "nothing can be read" "$(head -c 60000000 $disk | grep -ac 'root:x:0:0\|299999')" 0
is "open again" "$(try 'first one\n' cryptsetup open $disk again)" 0
is "fsck" "$(try '' fsck.ext3 -fn /dev/mapper/again)" 0
is "mount again" "$(try '' mount -o ro /dev/mapper/again $at)" 0
is "the same data" "$(sha256sum < $at/numbers)" "$sum"
is "the same files" "$(diff -r /etc $at/etc 2> /dev/null | grep -vc 'mtab')" 0
umount $at

# Passphrases, also while it is open
is "another one" "$(try 'first one\nsecond\n' cryptsetup luksAddKey $quick $disk)" 0
is "only somebody who knows one" "$(try 'nobody\nthird\n' cryptsetup luksAddKey $quick $disk)" 2
is "change" "$(try 'first one\nnew one\n' cryptsetup luksChangeKey $quick $disk)" 0
for word in "first one:2" "second:0" "new one:0"; do
    is "try $word" "$(try "${word%:*}\n" cryptsetup open --test-passphrase $disk)" "${word#*:}"
done
printf 'a file' > /tmp/key; printf second > /tmp/second
is "a file" "$(try '' cryptsetup luksAddKey $quick -d /tmp/second $disk /tmp/key)" 0
is "with the file" "$(try '' cryptsetup open --test-passphrase --key-file=/tmp/key $disk)" 0
is "remove" "$(try 'second\n' cryptsetup luksRemoveKey $disk)" 0
is "it is gone" "$(try 'second\n' cryptsetup open --test-passphrase $disk)" 2
is "close at the end" "$(try '' cryptsetup close again)" 0
is "erase" "$(try '' cryptsetup erase -q $disk)" 0
is "nothing fits" "$(try 'new one\n' cryptsetup open $disk secret)" 2

# Only root
is "others" "$(su alice -c "cryptsetup luksDump $disk" 2>&1 | grep -c 'Permission denied\|denied')" 1

if [ -n "$2" ]; then
    is "from Linux" "$(try 'linux\n' cryptsetup open /dev/$2 linux)" 0
    is "its data" "$(head -c 10 /dev/mapper/linux)" inner-data
    has "its sectors" "$(cryptsetup status linux)" "sector size:  4096"
    scatter /dev/mapper/linux
    is "close it to look again" "$(try '' cryptsetup close linux)" 0
    is "open it again" "$(try 'linux\n' cryptsetup open /dev/$2 linux)" 0
    is "pieces of large sectors" "$(compare /dev/mapper/linux)" same
    is "close it" "$(try '' cryptsetup close linux)" 0
fi
rm -f /tmp/pieces /tmp/piece /tmp/key /tmp/second /tmp/encryption.out
echo "encryption_check: $passed passed, $failed failed"
