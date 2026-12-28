# Versions, packages, and updates

A new version of Ristux arrives as a directory beside the old one. It starts once on trial, and
stays only if it works. What people have made or changed is not touched.

## Where things are

| Place | What it has |
|---|---|
| `/system/VERSION/` | All of one version: `bin`, `lib`, `usr`, `boot` with the kernel, and `etc` with the settings as they come. Nothing changes there, except when `pkg` adds a package |
| `/system/current` | A link to the version that is used |
| `/bin`, `/sbin`, `/lib`, `/usr` | Links into `/system/current` |
| `/etc`, `/home`, `/root`, `/var` | What belongs to this computer and its people |
| `/usr/local` | Leads to `/var/local`, so that it stays when the version changes |
| `/usr/share/pkg/packages.json` | Which packages this version has, and their files with checksums |
| `/boot/grub/grub.cfg`, `/boot/grub/grubenv` | The menu, which never changes, and what `pkg` tells it |

Changing one link replaces all programs at the same time. Two versions that have the same file
share it with a hard link, so a new one needs only the room for what is different. Programs that
ask for their real path see `/system/VERSION/bin/...`; paths that are written down should begin
with `/bin` or `/usr`, because old versions are removed.

If the disk is encrypted, `/boot` is a partition of its own, which GRUB can read. It has the menu,
`grubenv`, and for each version a copy of `/system/VERSION/boot`, which `pkg` makes before a start and
removes with the version. `grubenv` then also has `locked`, the partition with the system, and
`keyboard`, the layout for its passphrase. `pkg start` brings the latter up to date from
`/etc/vconsole.conf`, so another layout counts for the passphrase from the second start on.

## Updates

```
sudo pkg update       # what is new?
sudo pkg upgrade      # get it
sudo reboot           # use it
sudo pkg rollback     # go back to the version before, with the next start
pkg versions
```

`updates.service` looks once a day with `pkg check`, which also asks for newer packages of the
systems for Linux, above all Firefox (`linux outdated`). What it finds is in `/run/updates`. A login
shows it, and the desktop has a message. Nothing is installed without somebody who wants it.

The steps of `pkg upgrade`:

1. It gets the list of the server and checks its signature. A list that is older than the last one
   does not count, because somebody in between could show it to keep a mistake alive.
2. It gets the packages whose contents are different here, and checks their sums.
3. It makes `/system/.new-VERSION` from them, and from links to all files that stay the same. The
   sum of the contents of each new package must be the one in the list.
4. Once everything is on the disk, the directory gets its name. `grubenv` gets `next=VERSION`.

Until the restart nothing has changed, and `pkg rollback` forgets the new version. Then:

1. GRUB takes `next`, and removes it at once. So this version starts only this one time. If GRUB
   cannot load it, it goes on with `saved`, the usual one.
2. The kernel starts `/system/VERSION/bin/init`. During a trial it has `panic=10`: after an error of
   the kernel, or if `init` ends, the computer restarts, and that is the old version again.
3. `init` sees that `current` leads to another version, and runs `pkg start VERSION` before
   anything else. This brings the settings and accounts up to date, and changes the link last. If
   the power fails in between, the next start does the same again.
4. After 30 seconds, `pkg confirm` makes this version the usual one, unless the login could not
   start. It also removes all versions but this one and the one before.

A version that hangs needs somebody to restart the computer. That leads back to the old one, and so
does turning it off during the first 30 seconds. `/var/log/pkg.log` says what has happened. When
there is more than one version, GRUB shows them for two seconds, and a key stops the clock.

### Settings

`/system/VERSION/etc` has the settings as they come. `pkg start` compares three states of each file:
as it came with the old version, as it is in `/etc`, and as it comes with the new one.

| In `/etc` | What happens |
|---|---|
| Not changed by anybody | It becomes the new one, or goes away if there is none |
| Changed, or removed | It stays like that. If the new one is different, the log says where it is |
| Did not exist, and is new | It is added |

Going back is the same in the other direction. Users and groups that the system needs are in
`/usr/share/ristux/passwd` and `group`; missing ones are added, and none are removed.

What versions share is in `/var`. A program that changes the form of its files there has to
understand the form of the version before, too.

## Packages

Every file of `/system/VERSION` belongs to one package. `ristux` has all programs of this system,
because they are built and tested together. The kernel, the checks (`ristux-tests`), programs of
others, the compiler, Python, fonts, and data have packages of their own, so that an update does
not need to bring them again.

`pkg list`, `info`, `files`, `deps`, and `owner` show them, and `pkg verify` compares all files with
their checksums. `pkg search`, `install`, and `remove` are for packages that do not belong to the
system. They are added to the version that runs, without a restart, and come along to new ones.
They cannot replace files of others, and there are no scripts that run during an installation.

## The server

Any server with files will do, and it needs no trust:

| File | What it is |
|---|---|
| `index.json` | The version, and all packages with their contents, sizes, and checksums |
| `index.json.sig` | Signatures of it with Ed25519, one for each line, over `ristux packages 1`, a line break, and the file |
| `NAME-CONTENT.tar.xz` | A package. The name has a part of the sum of its contents, so it never changes |

`/etc/ristux/updates.conf` has the address. **There is no official server yet**, so it is empty.
Files with public keys, which end with `.pub`, are in `/usr/share/ristux/keys` and
`/etc/ristux/keys`. A list needs a signature from one of them. For a new key, a version signed with
the old one can bring it, and then lists can have both signatures for a while.

To make such a server:

```
make host-pkg
build/host/pkg key ~/ristux.key          # once; prints the public key
make release KEY=~/ristux.key            # writes to build/release
```

Copy the packages to the server first, then `index.json.sig`, and `index.json` last. The number of
the version is in `rootfs/release`; only a higher one counts as new. A package that people can add
is an archive with the paths `bin/...` and `usr/...`, and beside it a file `NAME.json` with `name`,
`version`, `content`, `size`, `needs`, and `about`, whose name goes to `pkg release`, too.

The sum of the contents is that of sorted lines, `f MODE SHA256 PATH` for a file and
`l TARGET PATH` for a link, with tabs between the parts. `tools/packages.rs` and
`programs/src/bin/pkg/store.rs` make it.

## Tests

`make check-updates` starts an installed disk through GRUB. With BIOS, a version arrives and stays,
and the way back works; wrong signatures and damaged packages change nothing. With UEFI, versions
arrive whose kernel cannot be loaded, whose `init` ends, and where nobody can log in. With
`RISTUX_ENCRYPTED=1`, `scripts/check_updates.py` does the same on an encrypted disk. The scenario
`pkg` checks the commands, and `scripts/unit_tests.py pkg` how settings and accounts are merged.

## Limits

- The boot loader itself, in the EFI partition or before the first partition, is not updated.
- Systems from before 2026.12 have no `/system` and need a new installation.
- An update replaces packages as a whole. There are no differences between two files.
- `linux upgrade` renews Firefox and other programs for Linux; `pkg` does not.
