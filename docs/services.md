# Services

`init` starts one program for everything that runs in the background:
`systemctl --manager` (`programs/src/bin/systemctl`). When it crashes, `init` starts it
again, and it ends what the last one had started before it begins anew.

It is not systemd, but it has the files, commands, and messages of systemd, because
people, packages, and coding agents know those already:

- **Units** are in `/etc/systemd/system`, `/run/systemd/system`, and
  `/usr/lib/systemd/system`, with changes in `NAME.service.d/*.conf`, and templates such as
  `web@.service`. A unit is read when it starts, so `daemon-reload` does nothing.
- **What starts with the system** is linked in `multi-user.target.wants`, by
  `systemctl enable`. `After=` and `Before=` give the order. Other targets count as reached.
- **What is not supported is said.** A setting that has no effect here, above all one that
  should protect something, is a warning in the journal and in `systemctl status`.
- **The processes of a service** are those in the session of its first process, and what
  they start. A process that begins a session of its own and loses its parent is not found
  any more; there are no groups of processes in the kernel for this yet.

`/var/log/journal/journal.jsonl` has a line of JSON for each line that a service writes.
After 16 MiB, a new file starts, and only the last old one stays. `journalctl` reads the
files itself, so their permissions decide who can: root and the group `adm`. `logger` goes
through the manager, which writes who it was.

Everybody can ask the manager through `/run/services.sock` how services are, but only root can
change something. Sandboxes do not get this socket, since the services run outside of
them.

## Wi-Fi

`wifi serve` (`programs/src/bin/wifi`) runs if the computer has a radio (`/dev/wifi`). It joins the best
network that it knows, looks for another one when that is lost, and keeps what it knows in
`/etc/wifi.conf`, which only root can read. That file has the key that comes from the password and the name of
the network, and not the password. `programs/wifi` has its parts, which know neither files nor time, so
tests can play a whole evening in a moment.

The command `wifi`, the settings, and the panel ask it through `/run/wifi`, one line for each question.
Everybody may look, but only root and people at the computer may change something, as with sticks. A network
that nobody has chosen is never joined, also not an open one.

## Sticks and memory cards

`volumes.service` runs `/bin/volumes serve`. It watches `/dev`, and finds volumes on what can be taken
away: USB and cards. It leaves alone what the system runs from, the stick that it was started from,
and partitions of boot loaders.

- **Opening.** A volume opens by itself while a program of a user watches, which the panel of the
  desktop does all the time and `udisksctl monitor` on a console. Then it is at `/media/USER/NAME`,
  its files belong to this user, and programs on it get no more rights (`nosuid`). Without anybody
  there, nothing opens. `mount /dev/sdb1`, `udisksctl mount -b /dev/sdb1`, and a click in Files open
  it, too.
- **Closing.** The button in Files, `eject`, and `umount` save everything first. If a program still
  uses the volume, the message says which one. What was pulled out without that disappears, and the
  panel says so.
- **Who may.** The socket `/run/volumes` takes requests of everybody, and the kernel says who that
  is. Only root and people with a desktop or on a console of the computer can open and close.
- **No tricks.** The directory `/media/USER` belongs to root, so nobody can put a link where the
  service mounts something, and a label cannot lead to another directory.

The crate `programs/volumes` has the few lines that programs need to talk to it. The scenario
`automount` plugs sticks in and pulls them out.

## The time

`timesync.service` is `timedatectl --service` (`programs/src/bin/timedatectl`). It asks a server of
`/etc/systemd/timesyncd.conf`, at first each minute and then twice an hour, with the simple form of
NTP. A clock that is wrong by more than 0.4 seconds is set at once. Less than that goes away slowly,
so that no program sees a time twice. An answer counts only if it has a random number from the
question, but the protocol has no signatures: who controls the network can move the clock, as on
other systems.

The clock never begins before the time when the system was made, or before the last time that was
right, even with an empty battery. The hardware has UTC. After `timedatectl set-local-rtc 1` it has
the local time, as Windows wants it. A system that is only tried does not change the clock of the
hardware.

## Commands at certain times

`cron.service` runs `/bin/cron` (`programs/src/bin/cron`). It reads `/etc/crontab`, `/etc/cron.d`,
and the tables of the users, whose format and rules are those of Debian. There is no mail: what a
command says is in `journalctl -u cron`, unless `MAILTO` is empty.

- **`crontab` has no rights.** It sends a table to the socket `/run/cron.sock`, and the kernel says
  who asks. The tables are in `/var/spool/cron/crontabs`, which only root can read. A program in a
  sandbox does not reach the socket, so it cannot start something outside.
- **When the clocks change,** a command with a fixed hour runs once a day: later if its time was left
  out, and not again if its time comes twice. After a jump of more than three hours, what was in
  between is left out.
- **A computer that was off** does not run later what it has missed.

The scenario `cron` sets the clock to check this.

Missing: timers, activation by sockets, `Type=notify` (it counts as `exec`) and
`Type=forking`, services of single users, limits for memory and CPU, and running `ExecStop`
when the computer is turned off.

`scripts/quick_fixture.sh services` checks all this.
