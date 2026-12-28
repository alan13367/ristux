# SSH

`programs/ssh` has `ssh`, `sshd`, `scp`, `sftp`, `sftp-server`, `ssh-keygen`, `ssh-keyscan`,
`ssh-copy-id`, `ssh-agent`, and `ssh-add`. They have the options, files, and messages of OpenSSH, because people,
Git, Cargo, and coding agents know those already.

```sh
ssh-keygen                       # makes ~/.ssh/id_ed25519
ssh-copy-id alice@server         # allows it there
ssh alice@server
sudo systemctl enable --now ssh  # lets others in here, now and after each start
```

The server is off until somebody turns it on. `root` can only come in with a key, and nobody
with an empty password.

## The protocol

It is our own code, on the cryptography of `graviola`, which `curl` uses as well: neither has
C code. It needs a processor with AVX2, which most processors for PCs have since about 2015. `programs/ssh/src/transport.rs` has the
packets and keys, `connection.rs` the channels, and `relay.rs` moves the data. Nothing in them
waits, so one thread serves a whole connection.

| Part | Known |
| --- | --- |
| Key exchange | `mlkem768x25519-sha256`, `curve25519-sha256`, in the strict form if the other side knows it |
| Encryption | `aes256-gcm@openssh.com`, `aes128-gcm@openssh.com` |
| Keys of users | `ssh-ed25519`, `ecdsa-sha2-nistp256`, `rsa-sha2-512`, `rsa-sha2-256` |
| Key of the server | `ssh-ed25519` for our own, and all of the above for others |

There are few good choices for each purpose instead of a long list. OpenSSH has had one of
each since version 6.5. Computers that only allow `chacha20-poly1305` or AES-CTR, or that only
have a key of another kind, cannot be reached. `ssh-keygen` only makes Ed25519 keys. It can
use the others, also with a password.

## Keys in memory

`ssh-agent` keeps keys whose passwords were typed once, and `ssh-add` gives them to it. Programs
get signatures from the agent, and never a key. It only answers its own user and root.

```sh
eval "$(ssh-agent)"
ssh-add                          # asks for the password of ~/.ssh/id_ed25519
ssh -A alice@server              # programs there can use the agent, too
```

`AddKeysToAgent yes` in `~/.ssh/config` gives a key to the agent when `ssh` has asked for its
password. With `-A`, root of the other computer can use the keys as long as the connection is
there, so it is off unless somebody asks for it. The place at the other side is in
`/run/sshd-agents`, where only root can change something. `ssh-add -c` asks before each use, for
which `SSH_ASKPASS` has to name a program that can ask.

## The server

Every connection has two processes, as with OpenSSH, so that a mistake in the code that reads
what strangers send does not give them the computer:

- **`sshd --protocol`** speaks the protocol. It runs as the user `sshd` in a sandbox in which
  it reaches no files but its own program, no network but the connection that it was given,
  and no other processes.
- **`sshd --connection`** runs as root and never sees the network's data as such. It gets
  short messages (`link.rs`), and decides itself: it checks passwords and the signatures of
  keys, and reads `authorized_keys`. It signs with the key of the computer, but only what has
  the size of a hash. It starts the programs of the user, and gives their files to the other
  process.

Keys only count if nobody else can write `authorized_keys`, `~/.ssh`, or the home directory.
A wrong name takes as long as a wrong password, and gets the same answer. `command=`,
`restrict`, `no-pty`, `no-port-forwarding`, and `no-agent-forwarding` work in `authorized_keys`; a line with an
option that is not known does not count at all.

`ssh.service` stops only the listener, so that nobody is thrown out by a new setting. What was
started in `tmux` goes on when a connection ends; everything in the terminal itself gets
`SIGHUP`.

`sshd` refuses to start with settings that it does not know, because they could be meant to
keep somebody out. An installation that is older than the server has no user `sshd`, and
`journalctl -u ssh` says so.

## Copying

`scp` and `sftp` use the SFTP protocol, version 3, for which `sftp-server` is at the other end.
Clients before OpenSSH 9 use the protocol of the old `rcp` for `scp`. For them, `scp -t` and
`scp -f` are there (`old_copy.rs`), but our own `scp` does not start them at others. Names
that a server sends cannot lead out of the directory that was asked for.

## Missing

Shared connections (`ControlMaster`), forwarding of Unix sockets, X11, tunnels,
`Match` in `sshd_config`, `from=` in `authorized_keys`, certificates, security keys, and
compression.

`scripts/quick_fixture.sh ssh` runs `/bin/ssh_check` with our programs at both ends.
`scripts/unit_tests.py ssh/` on the development computer tests the protocol without a network.
After changes to the protocol, also try the programs of OpenSSH in both directions:
`make run-ssh` forwards port 10022 to the server.
