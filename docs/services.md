# Services

`init` starts one program for everything that runs in the background:
`systemctl --manager` (`programs/src/bin/systemctl`). When it crashes, `init` starts it
again, and what the last one had started has ended by then.

It is not systemd, but it has the files, commands, and messages of systemd, because
people, packages, and coding agents know those already:

- **Units** are in `/etc/systemd/system`, `/run/systemd/system`, and
  `/usr/lib/systemd/system`, with changes in `NAME.service.d/*.conf`, and templates such as
  `web@.service`. A unit is read when it starts, so `daemon-reload` does nothing.
- **What starts with the system** is linked in `multi-user.target.wants`, by
  `systemctl enable`. `After=` and `Before=` give the order. Other targets count as reached.
- **What is not supported is said.** A setting that has no effect here, above all one that
  should protect something, is a warning in the journal and in `systemctl status`.
- **The processes of a service** are all that it has started, also those that begin a session of
  their own and lose their parent. Each run of a service is a group in the kernel (see
  [abi.md](abi.md#groups)), which holds, counts, and limits them. When the manager crashes, the
  kernel ends them, so nothing ever runs twice.

## How it works

The manager is one thread that sleeps until something happens: a program ends, says something, somebody
asks, or a certain time comes. It never polls, so services that have nothing to do cost nothing.
`manager.rs` has this loop and the steps of each service, `program.rs` starts programs, `service.rs` says
where a service is, `timer.rs` and `calendar.rs` are about time, and `unit.rs` reads the files. Nothing in
the loop may wait for something else.

- **At the start,** all services begin at the same time, except for those that `After=` or `Before=` put
  behind another one, or `Requires=` lets fail with it. Circles are cut.
- **At the end,** `init` asks the manager to stop, and only then ends all other programs. Services stop at
  the same time, but whoever comes after another one at the start ends before it. `ExecStop=` and
  `ExecStopPost=` run, while the network and the disks are still there. A service has 10 seconds for this, or
  what `TimeoutStopSec=` says, up to 90. Whoever asks a second time to turn the computer off does not wait.
- **Stopping one** also stops those that need it (`Requires=`, `BindsTo=`, `PartOf=`).

## Limits

| Setting | What it does |
| --- | --- |
| `MemoryMax=` | The most memory of all processes together, such as `512M` or `20%`. When they need more, the one with the most is ended, and the result is `oom-kill` |
| `TasksMax=` | The most processes and threads |
| `AllowedCPUs=` | The processors, such as `0-1` |
| `Nice=` | How urgent it is |
| `LimitNOFILE=`, `LimitCORE=`, and so on | The limits of each single process |

`systemctl status` shows what a service uses now and has used at most. Memory is what belongs to it alone,
without the parts of programs that all share. `CPUQuota=`, `CPUWeight=`, `MemoryHigh=`, and `IOWeight=` have
no effect, and are named as warnings.

## Timers

A unit `NAME.timer` starts `NAME.service`, or what `Unit=` says. `systemctl enable` links it in
`timers.target.wants`, and `systemctl list-timers` shows what comes next.

- `OnBootSec=`, `OnStartupSec=`, `OnActiveSec=`, `OnUnitActiveSec=`, and `OnUnitInactiveSec=` count from the
  start of the computer, of the timer, and of the service, and from its end.
- `OnCalendar=` takes times such as `Mon..Fri 8:30`, `*-*-01 00:00`, `*:0/15`, `daily`, and with `UTC` at
  the end. A time that the change of the clocks leaves out comes right after the gap, and one that comes
  twice counts once. When somebody sets the clock, the kernel says so, and the manager looks again.
- With `Persistent=yes`, what was missed while the computer was off runs after the start. When a timer ran last
  is in `/var/lib/systemd/timers`.
- `RandomizedDelaySec=` waits up to so much longer. Timers are always exact, so `AccuracySec=` changes nothing.
- A timer waits while its service still runs, and the limit of five starts in ten seconds also counts for it.

`updates.timer` looks for updates once a day. `cron` stays for tables of users.

## Rights

Who reads what strangers send has no rights, so that a mistake there does not give them the computer:

| Service | Who reads it | What stays with root |
| --- | --- | --- |
| `ssh` | `sshd --protocol`, as `sshd`, a process for each connection | Checking who somebody is ([ssh.md](ssh.md)) |
| `timesync` | `timedatectl --ask`, as `timesync`, a process for each question | Setting the clock. It takes a few numbers from the other one, and checks them. |
| `wifi` | `wifi serve`, as `wifi`. It opens the radio and its socket before. | `wifi keep`, which only writes `/etc/wifi.conf` |
| `models` | `models serve`, as `models` | Nothing |

`cron` and `volumes` are root, because they start programs for others and mount. So is `updates`, which checks
the signature of what it gets. The users are in `tools/build_ext2_disk.rs`, and updates bring new ones. Without
its user, a service ends with the status 78 and is not started again. `User=` in a unit works, too, for services
that need nothing from root.

## The journal

`/var/log/journal/journal.jsonl` has a line of JSON for each line that a service writes.
After 16 MiB, a new file starts, and only the last old one stays. `journalctl` reads the
files itself, so their permissions decide who can: root and the group `adm`. `logger` goes
through the manager, which writes who it was. A program can write 10000 lines or 2 MiB in 30 seconds. What
is more than that is left out, and a line says how much, so that one of them cannot push out what all others
have said. `journalctl -b -1` shows the start of the system before this one, and `--list-boots` all of them.

Everybody can ask the manager through `/run/services.sock` how services are, but only root can
change something. Sandboxes do not get this socket, since the services run outside of
them.

## Wi-Fi

`wifi serve` (`programs/src/bin/wifi`) runs if the computer has a radio (`/dev/wifi`). It joins the best
network that it knows, looks for another one when that is lost, and keeps what it knows in
`/etc/wifi.conf`, which only root can read (see [Rights](#rights)). That file has the key that comes from the password and the name of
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

## What is missing

Activation by sockets, `Type=notify` (it counts as `exec`) and `Type=forking`, services of single users, and
shares of the processors (`CPUQuota=`, `CPUWeight=`).

The scenario `services` checks all this, also with a restart of the system.
