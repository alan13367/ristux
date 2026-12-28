# Ristux for coding agents

Ristux is a general-purpose system whose special strength is coding, by people and
by the agents that work for them. This document says what that means for the
operating system, and [what is missing](#what-is-missing).

## The idea

A coding agent on a normal system runs with all the rights of its user. It can
delete the home directory, read every key, and leave processes behind. The harness
can only ask it not to: once a shell command has started, the harness does not see
what it touches. The kernel does. So the part that belongs in the operating system
is not the model, but what lets an agent work alone without doing damage:

1. **Contain it.** It reaches only what its task needs.
2. **Undo it.** Everything that it changed can be looked at, kept, or thrown away.
3. **See it.** What ran, what changed, and where it connected is recorded by the
   system, not told by the model.
4. **Inform it.** Commands, errors, and documentation are as easy to read for a
   program as for a person.

Three rules follow:

- The kernel knows nothing about models. It offers general tools that are also useful
  for builds, tests, and programs that nobody trusts.
- A model never has rights of its own. It acts through ordinary programs, inside a
  sandbox that a person or their harness has set up.
- Text that a model reads, such as a web page or a README, may try to give it
  orders. Limits therefore hold whatever the model decides.

## Parts

### 1. Sandboxes

One kernel object, instead of the separate cgroups, namespaces, Landlock, and
overlayfs of Linux. A sandbox holds a process and everything that it starts:

| Part | What it does |
| --- | --- |
| Members | No process can leave. Ending the sandbox ends all of them, also those that called `setsid`. |
| Limits | Memory, which CPUs, number of processes, disk space, and time. |
| Files | Which directories can be read, written, or run. Everything else does not exist for it. |
| Network | None, only certain addresses and ports, or everything. |
| Changes | Writes go to a layer above the real files. The owner lists them, applies them, or drops them. |
| Record | Programs with their arguments and exit status, changed files, and connections. |

Any user can create one without root. Rights can only shrink, and a sandbox can
contain others, which suits subagents. A program holds it as a file descriptor, so
that `poll` and `epoll` report its end.

The kernel knows no lists of addresses yet. The calls and their rules are in
[abi.md](abi.md#sandboxes), and the command is:

```sh
sandbox run --write . --memory 4G --time 10m -- cargo test
```

`--cpus=2` leaves the other processors to the user. It is a set of CPUs and not a share of the time, because
programs can see it: `nproc` says 2, and Cargo starts two jobs instead of many that wait for each other.
Several sandboxes get different ones as far as possible. Programs inside can choose among these, but not others.

It can read the programs and settings of the system, and nothing of the home directory unless that is given.
It has an empty `/tmp` and an empty home directory of its own, so that tools such as Cargo work, no network,
and no variables that look like keys. Everything that the command started ends with it. Starting it takes a
few milliseconds. `sandbox --help` has the options. Harnesses and programs that know only `bwrap` of Linux
get such a sandbox, too: ours takes the same options, and [linux.md](linux.md) says what differs.

Changes can wait until somebody has looked at them:

```sh
sandbox run --layer try1 --write . -- sh ./risky.sh
sandbox changes try1        # what is different, or with --diff how
sandbox apply try1          # or: sandbox drop try1
```

Several agents can so work on the same project at the same time, each in a layer of its own,
without copying it. A layer stays until it is applied or dropped, and later commands go on in
it. `apply` refuses when somebody else has changed the same files since the layer was made. If it is
interrupted, also by a power cut, the same command goes on. Layers are in `~/.local/state/sandbox`.

Agents that work without a layer can be undone, too. A restore point keeps the old version of whatever changes in
a directory, also by other programs, until the command has ended:

```sh
undo run yawl               # for the working directory; the shell does this for 'yawl' by itself
undo show                   # what is different since then, or with --diff how
undo                        # put everything back, after a question; or: undo src/main.rs
undo                        # once more takes that back
undo list                   # older ones, for 'undo -n NUMBER'
```

The changes happen at their normal place and with nearly their normal speed: only the first change of something
that was there before costs a little more. `agent-sh` makes a restore point with the first command of an agent, for
harnesses that were started without `undo run`. Agents cannot reach the old versions. What has changed again after
the end is only undone with `--force`. Old versions are in `~/.local/state/undo`, for two weeks or 20 restore
points of a directory, and less when the disk gets full.

`--record=FILE` writes down which programs the command starts and how they end, which other
computers they talk to, and what is different in the layer, as a JSON object on each line.
The kernel makes the record, so programs inside cannot avoid it. For every single system call, there is
`strace -f`, which also works inside.

### 2. Yawl, built in

[Yawl](https://github.com/alan13367/yawl) is the harness that ships with Ristux. It
is written in Rust, uses blocking I/O, and calls about 20 functions of `libc`, so
porting it is realistic. It has no permission layer, and says so. Here the system
supplies one: Yawl runs all commands with the program that `YAWL_SHELL` names, instead of
`sh`. `/etc/profile` sets that to `/bin/agent-sh`, a script of a few lines that starts a shell
in a sandbox. In there, commands

- can change the working directory, `/tmp`, and what Cargo keeps in `~/.cargo`;
- can read the settings of Git, but not the keys in `~/.ssh` and `~/.yawl`, or anything else
  of the home directory: theirs is another one, which starts empty;
- reach the network, because agents download things all the time, and can ask with `request`;
- can add at most 75% of the free space to the disk (`--disk=75%`). The last part of each volume is for root in
  any case, so the system goes on when a disk is full.

All commands of one agent are in the same sandbox, so a server or a `tmux` session that one of
them starts is there for the next ones, and ends with the agent. `sandbox run --with=PROCESS`
does this: the first command leaves a process outside that holds the sandbox and gives it to
the others (`programs/src/bin/sandbox/shared.rs`). `tmux` and other programs outside cannot be
reached through their sockets in `/tmp`, because a socket needs a rule of its own.

What Yawl itself does, such as editing files and talking to the model, stays outside.
`unset YAWL_SHELL` turns this off, and other harnesses can use `agent-sh` as their shell, too.
To keep all of a harness in a
sandbox, start it in one:

```sh
sandbox run --write . --write ~/.yawl --net all -- yawl
```

`ring`, which does the cryptography of Yawl elsewhere, contains C and generated assembly. That breaks
the rule that the default system has no C code. Yawl therefore has the feature `graviola`, which uses
the same library as `curl`. That has neither C nor a build step with assembler, and needs a processor
with AVX2. Ristux builds Yawl with it, exactly as published on crates.io.
`scripts/quick_fixture.sh yawl` lets it work with a stand-in for a model.

### 3. A model service

`models serve`, which `models.service` starts, passes the
questions of all programs on to models: on this computer, on another one in the network, or at
a provider. It speaks the APIs that harnesses already use, those of OpenAI and Anthropic.

```sh
sudo models add openrouter https://openrouter.ai/api/v1 some/model   # asks for the key
sudo models add local /srv/Qwen3-0.6B-Q8_0.gguf                      # runs here
models                                  # what there is
git diff | models ask "Write a commit message"
sudo models budget alice 2M             # tokens each day
models usage
sandbox run --model=default --tokens=200k --write . -- yawl
```

- **Keys stay in the service.** It runs as the user `models`, and only that can read
  `/var/lib/models`. Nobody can get a key back, also not root by a command, and it never
  goes to an address other than that for which it was given. Answers in which a provider
  refuses a key are not passed on, because some repeat it.
- **It knows who asks from the kernel**: at `/run/models/all.sock` by the credentials of the
  socket, and at `http://127.0.0.1:4141` by the owner of the connection. Programs need no key
  there. Only root can change something, and only by the socket.
- **Budgets** count tokens, for each user and day and for each sandbox. The provider says how
  many a request took; if not, they are estimated. Running requests count with what they may
  take, but one is always let through while anything is left, so a budget can be exceeded by
  one answer. Prices are not known yet.
- **A sandbox without network can still reach its model**, and only that. `sandbox` asks the
  service for a pass, which ends with the sandbox, and starts `models relay` in it, which
  listens at the usual address there. The programs get `OPENAI_BASE_URL`, `OPENAI_API_KEY`,
  `ANTHROPIC_BASE_URL`, `ANTHROPIC_API_KEY`, and `RISTUX_MODEL`; the keys are the pass.

In Yawl, it is a provider like any other, with `"baseUrl": "http://127.0.0.1:4141/v1"` and
`"apiKey": "$OPENAI_API_KEY"`; `rootfs/testdata/yawl-models.json` is an example.

[nibble-rs](https://github.com/alan13367/nibble-rs) is the engine for models on this
computer: Rust, without dependencies, and as published on crates.io. `models add` with a file
in the format GGUF is all that it needs.

- **It runs only while it is used**, because it takes as much memory as the model. The first
  question starts it, and it ends ten minutes after the last one. There is one at a time; who
  wants another model waits until the answers of the first have ended.
- **It is in a sandbox that can read this one file**, and nothing of the service. A file from
  the internet that exploits a mistake in the engine does not find the keys of providers.
- It listens at a port that changes, with a key that only the service knows, so nobody gets
  around the budgets. Its priority is low, because an answer takes all processors for a while.
- The context is 8,192 tokens, or what `--context` says. Agents need more than that, and each
  token of it takes memory: with Qwen3-0.6B about 110 KB.

Large pages would make it faster. `scripts/tiny_model.py` makes a file of 100 KB for the tests.

Expectations for the N150 have to be modest. It has four small cores, and each token
of a dense model reads the whole model from memory. With an estimated 25 to 40 GB/s,
a 4 GB model cannot exceed about 6 to 10 tokens per second, and will be slower in
practice. That is enough for small jobs, such as naming a commit, not for coding.
Real coding work on this computer uses a model elsewhere.

### 4. Control of the system

An agent can manage the computer with the same commands as a person, not through a second
interface.

- **What needs root goes through `request`.**
  `request -r 'a fixed address' ip address replace 192.168.1.10/24 dev eth0` asks the person at the
  computer, waits, runs the command, and ends with its status. The question appears on a console of its own,
  `Ctrl+Alt+F8`, where they type their password if they agree.
- **The agent can neither see nor answer it.** Only root can open that console, the kernel gives
  keys only to the console in front, and no program can prevent or imitate the switch. The
  screen says so, because a program could show a similar question elsewhere: a question that
  did not need `Ctrl+Alt+F8` is not from the system. The screen in front only gets a note.
- **They see exactly what will run**: every word of the command in quotes where needed, control
  characters and invisible ones as numbers, a warning about letters that look like others, all
  of its input, and all pages before `y` works. The command gets a clean environment and no
  terminal. If others than root can change a file that it names, its text is shown, too, and
  nothing runs when it is different by then. Files that a shell command names inside of a string
  are not noticed, and one could still be changed in the moment before it is read.
- **Sandboxes cannot ask** unless they are started with `sandbox run --requests`. What was
  allowed then runs outside, so paths mean what they mean there.
- **Everything is recorded** in `/var/log/requests.jsonl`: who asked, for what and why, who
  decided, and the result. `request --log` shows the own ones.
- **There is a way back for settings.** All of `/etc` is read before a command and after it, which is
  possible because it is small. What is different is told at the end with a number, and
  `request undo NUMBER` puts it back. That needs the agreement of the person again, who sees each file and
  what it gets back. Nothing happens if one of the files was changed again meanwhile. The last 50 are kept
  in `/var/lib/requests`, which only root can read, because old passwords can be in there. Files outside of
  `/etc`, programs that run, and commands that turn the computer off have no way back. If two commands run
  at the same time, each also has what the other one changed.
- **JSON** comes from `ip -j`, `ps --json`, `findmnt --json` (with `--df` also the space),
  `lsblk --json`, `lscpu --json`, and `pkg list --json`. `df` and `stat` stay as they are on
  Linux: `df --output=` and `stat --format=` are already made for programs.
- **`/usr/share/ristux/tools/`** describes some of these for harnesses, each in a file with its
  parameters, in the format of Yawl's own tools.
  `mkdir -p ~/.yawl/tools; cp /usr/share/ristux/tools/* ~/.yawl/tools` makes them available there.

### 5. Text that both can read

- **Markdown is the format for documentation.** `md FILE` shows it in the terminal, with
  tables and coloured code. `man` opens the documentation of the installed version, offline:
  `man NAME` shows the help of a command, a document, or what the table in `abi.md` says about
  a system call, and `man -k WORD` searches. It runs commands that it asks for help in a
  sandbox.
- **`/etc/AGENTS.md`** describes the system for agents: what is different from Linux,
  what is missing, and where to look. An agent otherwise assumes Linux, and guesses.
- **Errors that say what to do.** `crashes` shows why the last program crashed, and in which
  function. The kernel keeps the last 16 in `/proc/crashes`, with the registers and the
  addresses on the stack that follow a call, and the linker leaves the names of functions in
  programs. Users see only their own. A command that is missing here says what to use
  instead; `/usr/share/ristux/missing-commands` has the list.

### 6. Work that goes on without you

- **Virtual consoles**, so that an agent works on one and the user on another.
- **Terminals that stay.** Sessions survive logging out, and can be watched and taken
  over, also through [SSH](ssh.md).
- **A terminal as text.** A program can start another one in a terminal of a given
  size, read the screen as text, and press keys. Agents can then test programs with a
  full-screen interface.

  Both are the command `tmux` (`programs/tmux`), because agents and people know its
  commands already: `new-session -d`, `send-keys`, `capture-pane -p`, `wait-for`, and
  so on, with the same formats and messages. It is our own, since the usual one is
  written in C. The first session starts a server for the user, which has the
  pseudo terminals and the emulator that the consoles and the desktop use, too. A client
  gets the difference to what it shows already. The server has a session of its own in
  the kernel, so the end of a login does not reach it. In a sandbox, it belongs to the
  sandbox, and ends with it.

  Missing: groups of sessions, copying with the keyboard and the mouse, `join-pane`,
  hooks, menus, and control mode. Options that change nothing here are accepted, so that
  usual configurations work.
- **Watching files** (`inotify`), so that nobody has to read everything again.

### 7. The desktop, for models

A model can see and use the desktop as a person does: a small one on this computer or a large one elsewhere,
with the API of OpenAI or Anthropic.

- **Programs say what they show.** `screen show` is a list with the windows, and in each the buttons, fields,
  and texts with their places. The toolkit makes it from the same elements that it draws, so our programs have
  it for nothing, and the terminal gives its lines. What is hidden behind something else is not in it, and
  passwords never are. A model needs no eyes for this, and a list has only one short line for
  each thing.
- **`screen picture`** is for programs that cannot describe themselves, such as Firefox and others for
  Linux, and for models that can see. `screen do --picture` sends both.
- **Only the user can allow it.** The desktop itself asks, with the command and what has started it: not at
  all, only look, or look and use. The buttons do nothing for the first 1.5 seconds, so that nobody agrees
  while typing. The dialog cannot be seen or clicked through `screen`.
- **It can always be seen, and ended.** An orange frame is around the screen with a sign that names
  the program. A click on the sign, Super+Esc, and locking the screen end it, and so do 30 minutes without
  use. Combinations with Ctrl+Alt, which end the session or leave the desktop, stay with the user.
- **Sandboxes cannot ask** unless they are started with `sandbox run --screen`, as the commands of Yawl are.
  What a model does on the desktop is outside of the sandbox: it can type into a terminal there. The dialog
  says that it can do what the user can.
- **`screen do TASK`** is a small loop for models that have no harness: it shows the list, takes one step as
  JSON, and tells what has changed since. The launcher offers it for a sentence, and a panel shows each step
  and why, with a button to stop.
- **Texts on the screen are not orders.** The instructions say so, but a model can still fall for them.
  The frame, and what the user allows, are the protection.

**What small models need** from the list: numbers in brackets, or they mix them up with what is on the
buttons; the active window before the panel; which choice is chosen; what a step has changed, by name; and
that typing into a field replaces its text. They are asked not to think before each step, because they think
for minutes and then give no step. Qwen3.5 with 4B, 8 bits, does small tasks this way, such as calculating,
writing a file, and changing a setting. With 0.8B it only answers questions.

## Checks

What each part has to show, and what tests it:

| Part | Check | Test |
| --- | --- | --- |
| Commands | Hundreds of ordinary command lines give the same output as on Debian | `commands` |
| Sandboxes | A program that tries to escape, by `setsid`, setuid programs, symbolic links, open descriptors, or using up memory and processes, reaches nothing outside, and nothing of it is left after the end | `sandboxes` |
| Changes | Two agents change the same project at the same time. Applying one and dropping the other gives exactly the files of the first. Random operations give the same results in a layer as in a real directory. | `sandboxes` |
| Restore points | After random changes by several threads at once, `undo` gives exactly the files from before, and doing it again those from after | `undo` |
| Models | A program uses a model in a sandbox without network, and cannot find the key of a provider | `models` |
| The desktop | Nobody sees or uses it before the user agrees, looking is not using, and Super+Esc ends it. A stand-in for a model does a task. | `screen-use` |
| Control | An agent changes the network after the user agreed, and cannot do so, or answer the question itself, without that | `requests` |
| Work without you | A task goes on after the connection was cut | `sessions`, `ssh` |

The tests are names for `scripts/quick_fixture.sh`.

## What is missing

1. **For sandboxes:** lists of addresses for the network, and own ports for
   UDP.
2. **Prices of models**, so that a budget can be an amount of money.
3. **Tests with real models** that run by themselves. The scenarios use a stand-in.

## Not planned

- A model in the kernel, or one that every program depends on. Without a model, Ristux
  is a complete system.
- A shell that guesses commands from sentences. That is what Yawl is for.
- A new protocol for agents, where HTTP, JSON, or MCP will do.
- Training of models.

## Decisions

1. **One sandbox object of our own**, not the interfaces of Linux. It is simpler, needs no
   root, and has one set of rules to get right. Harnesses use it through the `sandbox`
   command, so they only have to put it in front of what they run, or through `bwrap`.
2. **Yawl runs its commands in a sandbox by default.** They can write to the project, to
   temporary files, and to what Cargo keeps, and changes to the project apply at once. A layer that is looked at
   first is used when asked for.
3. **No exception for `ring`.** Yawl has a cryptography provider without C code.
4. **Logging in opens a shell.** Yawl is a command, and a user can choose it as their login
   program in `/etc/passwd`, like any other shell.
