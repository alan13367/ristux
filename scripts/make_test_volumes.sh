#!/bin/bash
# Makes the images in rootfs/testdata/volumes: ext4 in several forms, one of them cut off in the
# middle of its work, and NTFS. Each comes with a list of what Linux finds on it. This runs on
# Linux as root, needs e2fsprogs, ntfs-3g, attr, and xz, and leaves its results in /tmp/vol.
set -e; W=/tmp/vol; umount $W/m $W/n 2>/dev/null || true; rm -rf $W; mkdir -p $W/m $W/n; cd $W
fill() { cd "$1"; umask 022
 mkdir -p many deep/er/still 'with space'; (cd many; for i in $(seq 1 ${MANY:-700}); do echo $i > "a-file-with-a-longer-name-$i"; done)
 seq 1 90000 > large; echo hello > small; : > empty; printf 'Grüße, 日本語 🎉\n' > 'Grüße 日本 🎉'; seq 1 25 > deep/er/still/in; echo x > 'with space/a b'
 for i in $(seq 0 299); do printf "%04d" $i | dd of=holes bs=1 seek=$((i * 12288 + 5)) conv=notrunc status=none; done; truncate -s 5000000 holes
 truncate -s 100000 nothing; ln small deep/hard; seq 1 2000 > deep/changed; seq 5 9 | dd of=deep/changed bs=1 seek=3000 conv=notrunc status=none; }
own() { ln -s small short; ln -s "$(printf 'long/%.0s' $(seq 30))end" long; mkfifo -m 600 pipe; mknod disk b 8 1; chown 70000:80000 small; chmod 4750 large; chmod 1777 deep
 touch -d '2100-02-03 04:05:06.123456789 UTC' small; touch -d '1999-12-31 23:59:59.5 UTC' empty; echo early > early; touch -d '2040-01-01 UTC' early; }
list() { (cd "$1"; find . -mindepth 1 -printf '%P\t%y\t%m\t%U\t%G\t%s\t%T@\t%n\t%l\n' | grep -v '^lost+found' | sort | while IFS= read -r l; do p=${l%%	*}; if [ -f "$p" ] && [ ! -h "$p" ]; then s=$(sha256sum < "$p"); echo "$l	${s:0:16}"; else echo "$l	-"; fi; done); }
make_ext() { n=$1; shift; truncate -s ${SIZE:-24M} $n.img; mkfs.ext4 -q -L "$n" -U 01234567-89ab-cdef-0123-456789abcdef "$@" $n.img; mount -o loop $n.img m; (fill $W/m; cd $W/m; own); }
make_ext new -b 4096 -O inline_data,large_dir,metadata_csum,64bit -I 256; seq 1 15 > m/inside; mkdir m/tiny; echo 1 > m/tiny/a; fallocate -l 200000 m/prepared; seq 1 100 | dd of=m/prepared bs=1 seek=50000 conv=notrunc status=none; sync; umount m
make_ext old -b 1024 -O ^extents,^has_journal,^64bit,^metadata_csum,^resize_inode,meta_bg,sparse_super2 -I 128 -g 1024; echo far | dd of=m/far bs=1 seek=70000000 status=none; sync; umount m
make_ext cut -b 1024 -J size=4; sync; mv m/many/a-file-with-a-longer-name-7 m/moved; rm m/many/*-1?; for i in 1 2 3; do seq $i 3000 > m/late$i; sync m/late$i; done; rm m/late1; sync m; echo then > m/last; sync m/last; cp cut.img c2.img; umount m; mv c2.img cut.img
dumpe2fs -h cut.img 2>/dev/null | grep -i 'features'; for i in new old cut; do cp $i.img t.img; mount -o loop t.img m; list m > $i.list; umount m; done
truncate -s 24M win.img; mkntfs -q -F -Q -L Fenster -c 4096 win.img > /dev/null 2>&1; ntfs-3g -o compression,permissions win.img n; (fill $W/n); mkdir n/packed; setfattr -h -v 0x00000800 -n system.ntfs_attrib_be n/packed; seq 1 60000 > n/packed/numbers; cp n/large n/packed/large; echo tiny > n/packed/tiny; head -c 150000 /dev/urandom > n/packed/random; { head -c 70000 /dev/zero; seq 1 3000; head -c 200000 /dev/zero; echo end; } > n/packed/mixed; sync; umount n
mount -t ntfs3 -o loop win.img n && { ln -s small n/short; ln -s deep/er/still/in n/link; umount n; } || echo no ntfs3
ntfs-3g -o ro,permissions win.img n; list n > win.list; umount n
rm -f t.img; for i in new old cut win; do xz -6kf $i.img
    # Of the many small files, some are enough.
    { echo "# $(wc -l < $i.list) files"; grep -v $'^many/[^\t]*[^7]\tf' $i.list; } > t.list; mv t.list $i.list; done
ls -la *.xz *.list
