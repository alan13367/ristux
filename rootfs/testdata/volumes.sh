#!/bin/bash
# Checks the commands for volumes, and with them the volumes with FAT and exFAT, and with ext2.
# volumes_check DISK DISK destroys what is on two disks: one with 40 MiB, and one with 300.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
status() { "$@" > /tmp/volumes.out 2>&1; echo $?; }
small=/dev/$1 large=/dev/$2 at=/tmp/volumes
mkdir -p $at

# The kernel, on every kind of volume
for kind in 12 16 32 exfat; do
    disk=$small; [ $kind = 32 ] || [ $kind = exfat ] && disk=$large
    if [ $kind = exfat ]; then name=exfat; made=$(status mkfs.exfat -L Karte $disk)
    else name=vfat; made=$(status mkfs.vfat -F $kind -s $((kind == 12 ? 32 : 4)) -n STICK $disk); fi
    is "mkfs $kind" "$made" 0
    result=$(fat_check $name $disk | tr -d '\r')
    has "fat_check $kind" "$result" ", 0 failed"
    case "$result" in *", 0 failed"*) ;; *) echo "$result" ;; esac
    is "fsck $kind" "$(fsck $disk > /tmp/volumes.out; echo $?)" 0
done

# What is where
has "blkid" "$(blkid $large)" 'LABEL="Karte" UUID='
has "the type" "$(blkid $large)" 'TYPE="exfat"'
is "mkfs with everything" "$(status mkfs -t vfat -F 16 -n "MY DATA" -i 1234ABCD $small)" 0
is "blkid again" "$(blkid -s LABEL -s UUID -s TYPE $small)" "$small: LABEL=\"MY DATA\" UUID=\"1234-ABCD\" TYPE=\"vfat\""
is "by label" "$(status mount LABEL="MY DATA" $at)" 0
has "lsblk" "$(lsblk -no MOUNTPOINT $small)" "$at"
is "mkfs of what is mounted" "$(mkfs.fat $small 2>&1)" "mkfs.fat: $small contains a mounted filesystem: $at"
is "fsck of what is mounted" "$(status fsck.fat -y $small)" 8
is "umount of the device" "$(status umount $small)" 0
is "by number" "$(status mount UUID=1234-abcd $at -o ro,uid=1000)" 0
has "mount shows it" "$(mount -t vfat)" "$small on $at type vfat (ro,uid=1000,gid=0,fmask=0022,dmask=0022)"
is "findmnt shows it" "$(findmnt -no SOURCE,FSTYPE $at)" "$small vfat"
is "nothing changes there" "$(touch $at/x 2>&1)" "touch: cannot touch '$at/x': Read-only file system"

# Messages
is "twice" "$(mount $small $at 2>&1; echo $?)" "mount: $at: $small already mounted or mount point busy.
32"
is "umount" "$(umount $at 2>&1; echo $?)" 0
is "umount again" "$(umount $at 2>&1; echo $?)" "umount: $at: not mounted.
32"
is "no such directory" "$(mount $small /tmp/nosuch 2>&1)" "mount: /tmp/nosuch: mount point does not exist."
is "no such device" "$(mount -t vfat /dev/nosuch $at 2>&1)" "mount: $at: special device /dev/nosuch does not exist."
is "no such type" "$(mount -t nosuch $small $at 2>&1)" "mount: $at: unknown filesystem type 'nosuch'."
is "the wrong type" "$(status mount -t ext2 $small $at)" 32
is "no such label" "$(mount LABEL=nosuch $at 2>&1; echo $?)" "mount: can't find LABEL=nosuch.
1"
chmod 755 $at
is "not for users" "$(su alice -c "mount -t vfat $small $at" 2>&1)" "mount: $at: must be superuser to use mount."
is "busy" "$(mount $small $at; cd $at; umount $at 2>&1)" "umount: $at: target is busy."
is "lazy" "$(cd $at; umount -l $at 2>&1; echo $?; ls -a | wc -l)" "0
2"

# Damage
for i in {1..50}; do mount $small $at 2>/dev/null && break; sleep 0.1; done
mkdir $at/directory; head -c 3000000 /dev/urandom > $at/directory/data; cp /etc/passwd $at; sync; umount $at
# The third sector of the first table.
table=$(od -An -tu2 -j14 -N2 $small)
dd if=/dev/zero of=$small bs=512 seek=$((table + 2)) count=1 conv=notrunc 2>/dev/null
is "damage is found" "$(status fsck.fat -n $small)" 4
is "nothing was changed" "$(status fsck -n $small)" 4
is "repair" "$(status fsck.fat -a $small)" 1
is "it is right again" "$(status fsck $small)" 0
mount $small $at; is "what was not damaged" "$(cmp $at/passwd /etc/passwd 2>&1; ls $at)" "directory
passwd"
umount $at
is "a file as a volume" "$(rm -f /tmp/image; mkfs.fat -C /tmp/image 1440 > /dev/null; blkid -s TYPE -o value /tmp/image; status fsck /tmp/image)" "vfat
0"
is "too small" "$(status mkfs.fat -F 32 -C /tmp/image2 100)" 1
rm -f /tmp/image /tmp/image2

# ext2, and ext3 with its journal
for kind in ext2 ext3; do
    is "mkfs $kind" "$(status mkfs.$kind -q -L Disk -U 12345678-1234-4234-8234-123456789abc $large)" 0
    is "blkid $kind" "$(blkid -s LABEL -s UUID $large)" "$large: LABEL=\"Disk\" UUID=\"12345678-1234-4234-8234-123456789abc\""
    is "mount $kind" "$(status mount -t $kind $large $at)" 0
    mkdir -p $at/a/b; cp -rL /etc $at/a; ln -s ../etc $at/a/b/link; ln $at/a/etc/passwd $at/hard
    head -c 30000000 /dev/urandom > $at/big; before=$(cat $at/big | sha256sum); : > $at/empty
    is "files on $kind" "$(diff -r /etc $at/a/etc 2>&1; ls $at)" "a
big
empty
hard
lost+found"
    is "fsck of what is in use" "$(status fsck.$kind -y $large)" 8
    rm -r $at/a/etc/ssl 2>/dev/null; sync; is "umount $kind" "$(status umount $at)" 0
    is "fsck $kind" "$(status fsck -f $large; tail -1 /tmp/volumes.out | cut -d, -f1)" "0
$large: clean"
    # Without superblock and list of groups, there are only the copies in the second group.
    dd if=/dev/zero of=$large bs=1024 seek=1 count=1 conv=notrunc 2>/dev/null
    dd if=/dev/zero of=$large bs=4096 seek=1 count=1 conv=notrunc 2>/dev/null
    is "damage on $kind" "$(status fsck.$kind -fn $large)" 4
    is "repair of $kind" "$(status fsck.$kind -y $large)" 1
    is "$kind is right again" "$(status e2fsck -fn $large)" 0
    mount $large $at
    is "what was on $kind" "$(cat $at/big | sha256sum) $(cat $at/hard)" "$before $(cat /etc/passwd)"
    umount $at
done
is "blocks of 1024" "$(status mke2fs -t ext3 -b 1024 -m 0 $small; status mount $small $at)" "0
0"
is "room" "$(cp /etc/passwd $at; umount $at; status fsck -f $small)" 0
is "a wrong size of blocks" "$(status mkfs.ext2 -b 1000 $small)" 1
is "no ext4" "$(status mke2fs -t ext4 $small)" 1

# Volumes of other systems, with a list of what Linux finds on them
list() { (cd $at; find . -mindepth 1 -printf '%P\t%y\t%m\t%U\t%G\t%s\t%T@\t%n\t%l\n' | grep -v '^lost+found' | sort |
    while IFS= read -r line; do file=${line%%$'\t'*} sum=-
        [ -f "$file" ] && [ ! -h "$file" ] && sum=$(sha256sum < "$file")
        printf '%s\t%s\n' "$line" "${sum:0:16}"; done); }
for name in new old cut win; do
    xz -dc /usr/share/testdata/volumes/$name.img.xz > $small
    kind=ext4 label=$name; [ $name = win ] && kind=ntfs label=Fenster
    is "label of $name" "$(blkid -o value -s LABEL $small)" $label
    is "$name can only be read" "$(status mount -w $small $at)" 32
    is "mount $name" "$(status mount $small $at; cat /tmp/volumes.out)" "0
mount: $at: WARNING: source write-protected, mounted read-only."
    is "kind of $name" "$(findmnt -no FSTYPE,OPTIONS $at | cut -d, -f1 | tr -s ' ')" "$kind ro"
    [ $name = old ] || is "room of $name" "$(($(stat -fc '%f < %b && %f > 0' $at)))" 1
    list > /tmp/volumes.list
    is "files of $name" "$(wc -l < /tmp/volumes.list)" "$(head -n 1 /usr/share/testdata/volumes/$name.list | cut -d ' ' -f 2)"
    # Devices of other systems mean nothing here, and NTFS has no rights that Ristux knows.
    same='/^disk/d'; [ $name = win ] && same=$'s/^([^\t]*\t.\t)[0-7]*/\\1/; s/(\td\t\t0\t0\t)[0-9]*/\\1/'
    is "what is on $name" "$(diff <(grep -v $'^many/[^\t]*[^7]\tf' /tmp/volumes.list | sed -E "$same") \
        <(sed -E "1d; $same" /usr/share/testdata/volumes/$name.list) | head -n 6)" ""
    is "no changes on $name" "$(status touch $at/x; status rm $at/small; status cp /etc/passwd $at/deep)" "1
1
1"
    is "umount $name" "$(status umount $at)" 0
done

# Partitions
ask() { parted -s "$large" "$@" > /tmp/volumes.out 2>&1; echo $?; }
is "a table" "$(ask mklabel gpt)" 0
is "two partitions" "$(ask mkpart Data 1MiB 100MiB mkpart Rest 100MiB 100%)" 0
is "both are there" "$(lsblk -rno TYPE $large | tr '\n' ' ')" "disk part part "
is "a name" "$(ask name 2 'My rest'; lsblk -no PARTLABEL ${large}2)" "0
My rest"
is "one over another" "$(ask mkpart Bad 50MiB 120MiB)" 1
is "it says so" "$(grep -c '^parted: Error' /tmp/volumes.out)" 1
is "ext2 of somebody" "$(status mkfs.ext2 -q -L data -E root_owner=1000:1000 ${large}1)" 0
is "e2fsck of it" "$(status e2fsck -fn ${large}1)" 0
is "mount a partition" "$(status mount ${large}1 $at)" 0
is "the owner" "$(stat -c %u:%g $at)" 1000:1000
is "no deleting what is open" "$(ask rm 1)" 1
is "no new table either" "$(ask mklabel msdos)" 1
is "it is still there" "$(status umount $at; status e2fsck -fn ${large}1)" "0
0"
is "delete" "$(ask rm 2; lsblk -rno TYPE $large | tr '\n' ' ')" "0
disk part "
is "make larger" "$(ask resizepart 1 200MiB; blockdev --getsize64 ${large}1)" "0
$((199 * 1048576))"
is "the files stay" "$(status e2fsck -fn ${large}1)" 0
is "a table of old PCs" "$(ask mklabel msdos mkpart primary 1MiB 50MiB; blkid -o value -s PTTYPE $large)" "0
dos"
is "a word that means nothing" "$(ask explode)" 1
dd if=/dev/zero of=$large bs=1M count=1 conv=notrunc 2> /dev/null

rmdir $at
echo "volumes.sh: $passed passed, $failed failed"
