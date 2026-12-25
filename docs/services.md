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

Missing: timers, activation by sockets, `Type=notify` (it counts as `exec`) and
`Type=forking`, services of single users, limits for memory and CPU, and running `ExecStop`
when the computer is turned off.

`scripts/quick_fixture.sh services` checks all this.
