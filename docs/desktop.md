# The desktop

The terminal is a complete system of its own, and the desktop is another virtual console beside it:
press `Ctrl+Alt+F7`, and log in. It should be:

- **Customisable** like KDE: panels, widgets, themes, fonts, shortcuts, and how windows behave,
  floating or tiled. All of it is in text files that apply at once, and the settings program edits
  the same files.
- **Light and fast.** It draws only what has changed, and does nothing while nothing happens. Tests
  hold it to limits for memory, start, and the time from a key to the screen.
- **Robust.** Panel, launcher, and settings are programs of their own. When one of them crashes,
  windows stay, and it starts again.

## The parts

```
 programs:   terminal   files   settings   panel   launcher   ...
                 \        |        |         |       /
                  Wayland, over a socket in $XDG_RUNTIME_DIR
                                   |
 compositor: windows, input, what goes where          (one for each session)
             a list of shapes and pictures  ->  renderer: the GPU, or the CPU without one
                                   |
 seat:       starts the compositor as the user, and gives it the screen, keyboard, and mouse
                                   |
 kernel:     /dev/dri/card0, renderD128     /dev/input/event*     /dev/tty1 ... tty8
```

Each line only knows the one below it. The kernel knows nothing about windows.

## Decisions

- **The screen is a DRM device**, `/dev/dri/card0`, with the calls of Linux for modes and simple
  buffers, as its driver `simpledrm` has them for the screen that the firmware set up. Programs
  draw into ordinary memory. If there is a driver for the chip, it reads that memory itself, and otherwise
  the kernel copies what they say has changed.
  - The memory of the card is never mapped into a program. So the kernel can take the screen away
    at any time without asking, and a desktop that hangs cannot keep anybody from a terminal.
  - Reading that memory is very slow. A program with a copy of its own does not have to.
  - A driver for a graphics chip adds more modes behind the same calls, and real page flips: the desktop has
    two pictures, which change places when the monitor has got the last row, so nothing tears. In the one
    that is drawn next, it first copies what was new in the other one and is not drawn again anyway. The GPU
    draws those parts again instead.
- **The GPU draws the desktop** where there is a driver for it (`programs/gpu`), with commands and two small
  shaders of our own, without Mesa. Large pictures are in memory that both processors use, so nothing is
  copied for it, and the pictures for the screen are in tiles, into which it draws several times as fast.
  - The CPU draws the same without a GPU. If the GPU fails or needs more than 2 seconds, it starts again once,
    and the CPU draws from then on if that happens twice in a minute. `RISTUX_PAINTER=cpu` in the environment
    of `desktop` chooses the CPU, and `hangs` lets the GPU hang after a while, for checks.
  - The GPU reads four rows at once of pictures without tiles, so `programs/gpu` lets them start where these
    match the rows of the screen. Otherwise a window takes twice as long at most heights.
  - The desktop waits until the GPU is done, because a picture takes less time than one on the screen.
- **Virtual consoles as on Linux.** `/dev/tty1` to `tty6` are terminals, and the desktop is on `tty7`.
  `Ctrl+Alt+F1` to `F8` switch, and among terminals also `Alt+F1` to `F6`; so does `chvt 7`. On a Mac with
  QEMU, that is Fn+Control+Option+F7. The kernel handles these keys before any program sees them, also when
  one has grabbed the keyboard. `/dev/tty0` is the one in front. Only the first terminal has a login from
  the start; the others get theirs when somebody goes there.
- **Who is in front gets the input.** An open `/dev/input` file belongs to a console, and is quiet
  while another one is in front. A key that is held while switching is released for the one that
  loses it.
- **A seat program**, small and with the rights of root, is the session on `/dev/tty7`, as `login`
  is on a terminal. It finds out who the user is, opens the screen and all input devices, which
  belong to its console because it does, and starts the compositor as that user. The two have a
  private pair of sockets, over which the open files go, also those of devices that are plugged in
  later. Nothing listens anywhere, so nobody else can ask for them. When the session ends, `seat`
  revokes them, so that a program that is left cannot read the password of the next user.
  Giving the devices to the user, as `login` does with terminals, would be simpler, but then any
  program of that user could read what is typed on another console, such as passwords.
- **Only `seat` looks at passwords.** Before somebody has logged in, it runs the compositor with
  `/bin/greeter` as the user `greeter`, who owns nothing. The greeter sends what was typed over a
  socket that only it has, and hears whether that was right. When it has ended, `seat` starts the
  desktop of the user, with a new connection to the devices. No shortcut starts a program before
  that. Without the greeter, or when it does not work, the same terminal asks with text.
- **Pulling things** is the usual protocol, with what happens to them: moved, or copied with `Ctrl`.
  The program that takes files works on them itself, so the one they come from may end. A program can
  only read what is above it or was let go there. `Files` moves them, and a terminal types their
  names, quoted for the shell.
- **The lock is a state of the compositor.** `Super+L`, or 15 minutes without anybody there, hides
  everything and takes the keyboard and the mouse from all programs. Only the windows of the greeter
  that the compositor has started for this are shown. If it crashes, the screen stays locked, and it
  starts again. `seat` looks at the password, as for a login, but only at that of this user.
- **What comes first** is `start = desktop` or `start = terminal` in `/etc/ristux/system.conf`. `init`
  shows the console of the desktop then, if there is a screen for it. The first terminal always
  has its login, so a desktop that is broken keeps nobody out.
- **A compositor of our own** in Rust, without C, like the rest of the system. It speaks Wayland
  with the stable protocols `xdg-shell`, `layer-shell` for panels, and `wl_shm` for pictures. A program that
  shows a film keeps the screen from being locked (`idle-inhibit`), but only while its window can be seen.
- **Programs that draw with the GPU** hand over its memory (`linux-dmabuf`, version 4), which the desktop draws
  without copying it. It is offered only while the GPU draws the desktop. A picture that is not finished yet
  waits, with what the program has sent after it, and the older one stays until then.
- **The memory of programs is read, never mapped.** A program can cut off a file at any time, and
  whoever has it mapped then dies. So `pread` copies the parts that are new, and the program gets
  its buffer back at once. A graphics card needs such a copy, too.
- **Who only asks for the time of the next picture** gets it at the last moment, because most programs send
  a picture right afterwards, which would otherwise come one too late. With the GPU, the desktop also draws at
  the last moment, about 2 ms before the screen needs the picture. So a film and the bar above it, which come
  from two threads, are in the same one.
- **A list of what is on the screen** is made for each picture and compared with the last one. Only
  what differs is drawn, and nothing at all while nothing changes.
- **Panel, launcher, and notifications are ordinary programs** that the compositor starts, and
  starts again when they crash. After five crashes in a row, a program stays away.
  - They use `wlr-layer-shell` for their places, `wlr-foreign-toplevel-management` for the list of windows,
    and `ext-workspace` for the workspaces, as on other compositors. Only programs that the compositor
    starts itself, over a connection of their own, find these. Any other program could cover the screen,
    take the keyboard, ask for a password, and read the titles of all windows.
  - What they want of the session, such as the launcher or turning off, are lines on their standard
    input, which is a socket. The compositor asks `seat` to turn off or restart, because whoever
    sits at the computer could press its button as well.
  - The launcher is started anew each time, so it needs no memory while nobody looks for anything.
- **All settings are text files** in `~/.config/ristux/`, which apply when they are saved. A mistake
  in one line leaves out only that line, and the settings say where it is. `programs/settings` reads
  and writes them; changing one value keeps the comments and the order of the rest. The program with
  buttons for them, `settings`, does nothing that an editor could not do.
- **What programs complain about** is in `~/.local/state/ristux/desktop.log`, and that of the session
  before in `desktop.log.old`.
- **Crates instead of a framework.** `wayland-server` speaks the protocol without any C,
  `tiny-skia` draws shapes, and `swash` lays out and draws text. `smithay` has far more than this
  needs, and its own way to handle devices. Each of the crates is behind an interface of ours, so
  that it can be replaced. `cosmic-text` would add an editor and a search for fonts on top of
  `swash`; two families whose place is known need neither.
- **One terminal and one keyboard for both worlds.** The crates `terminal` and `keyboard`, at the top
  of the repository, need no system. The kernel uses them for its consoles, and the desktop for its
  windows, so a program behaves the same on both, and a mistake is only repaired once.
- **What programs with windows share** is in `programs/drawing` (areas, pictures, text), which the
  compositor uses, too, and in `programs/window` (a window, its events, the clipboard).
- **A toolkit of our own,** `programs/toolkit`. A program makes a tree of elements from what it knows,
  after every change, and the toolkit compares what that looks like with the last one and draws only
  the difference. So a program never has to say what it has changed, and cannot forget it. Rows of
  long lists are only made when they can be seen. `iced` or `egui` would bring a graphics card, their
  own fonts, and ten times the size.
- **One number for all sizes.** `text-size` makes everything else grow with it, so it is also the
  setting for screens with many small pixels.
- **Messages at the corner of the screen** come over a socket beside the one for windows, as a few
  lines of text (`programs/shell/src/notices.rs`). The compositor holds it, and starts `notices` when
  one arrives; the program ends with the last message. So nothing runs while there are none, and a
  message is not lost when several come at once. `notify-send` works as on other systems, where it
  uses D-Bus, which Ristux does not have. Programs in a terminal use the sequences `OSC 9` and
  `OSC 777`, which also work over SSH. They are shown when the window is not in front.
- **No program can see the screen,** unless the user [allows it](#programs-that-use-the-desktop). For a
  picture of it, the compositor draws everything once more without the pointer, and gives that to
  `/bin/screenshot`, which it starts itself when the user presses the key. The picture is in memory that
  only this program gets. While the screen is locked, the key does nothing.
- **Long text is an element of the toolkit.** `editor()` shows a `Document`, which belongs to the
  program and knows the lines, the cursor, and what can be undone. Only the rows that can be seen are
  laid out. All characters are as wide as each other, and long lines go on in the next row.
- **Choosing a file** is a mode of `files`: `files --choose open` and `--choose save` write the path to
  the standard output. So there is one list of files for everything.
- **Icons are lines,** from Lucide under the ISC license, and are drawn in the size and color that is
  needed. `scripts/make_icons.py` makes `programs/drawing/src/icons.rs` from them.
- **Programs are found by `.desktop` files** in `/usr/share/applications` and
  `~/.local/share/applications`, as on other systems, also for the kinds of files that they open.
  Those in the systems of the command `linux` are found, too; see [linux.md](linux.md).
- **Two families of fonts,** Inter for what people read and JetBrains Mono for terminals. Users can
  choose others, and put more into `~/.local/share/fonts`. What a font does
  not have comes from any other font below `/usr/share/fonts`: Noto Sans CJK for Chinese, Japanese,
  and Korean, and Twemoji for emoji, in color. `scripts/fetch_fonts.sh` fetches them for the image and
  compares their checksums. The kernel maps them, so all programs share one copy in memory. `LANG`
  decides which shape a character has that differs between countries. In a terminal, characters keep
  their one or two columns, so an emoji made of several shows each of them.
- **A terminal keeps the size of its lines.** When a window gets narrower, long lines are cut off
  and not wrapped again. Programs on the whole screen draw themselves again anyway.

## Programs

`programs/desktop` is the compositor and `programs/terminal` the terminal. The others are in `programs/shell`:

- `panel`: programs and their windows, the network, the volume, a calendar, and turning off. A click shows or
  hides a window, and the right button opens another one. It also rings, and tells ten minutes before an event
  begins, so no other program has to run for `clocks` and `calendar`. Nothing rings while nobody is logged in,
  while the computer is off, or when all panels are hidden.
- `launcher`, with the Super key: programs, commands for a terminal, calculations, and ending the session.
- `terminal`: 10,000 lines of history, marks words and lines, tells programs about the mouse, and changes the
  size of its text. `Ctrl+Alt+T` and `Super+Enter` open one.
- `settings`: how the desktop looks and works, and pages for what belongs to the whole computer, such as the
  network, the firewall, users, date and time, and updates. The program has no rights for these: it shows the
  commands that it wants to run, asks for the user's password, and gives it to `sudo`. So a terminal can do all
  of it as well, and nothing else has to be trusted. New passwords go to `passwd` through a pipe, because
  everybody can see the words of a command.
- `files`: copies, moves, renames, and deletes, with a trash as other desktops have it.
- `editor`: text and code with colors, a search, and undoing. When another program has changed the file, it
  reads it again, or asks if the user has changed it, too: agents and people often work on the same file.
- `pictures`: PNG and JPEG files, and the arrow keys for those beside it.
- `player`, in `programs/player`: MP3, AAC, ALAC, FLAC, Vorbis, and WAV, with the decoders of Symphonia, and
  films. `player --no-window FILE` plays only the sound, in a terminal.
  - *Films* are MP4 or Matroska files with H.264, 8 bits, and whole pictures, up to 4096 pixels wide. The crate
    `programs/video` reads them and has the GPU decode them. All others, and all films without a GPU, open in
    another program that says it can show them, such as Firefox. Without one, only the sound plays.
  - *The sound is the clock.* A picture is shown when the sound in the speakers has come to it, and left out if
    it is too late. Without a sound card, the clock of the computer takes its place.
  - *The film has a surface and a thread of its own,* so the bar and the menus never hold it up.
  - `player --report FILE` plays once, and says how many pictures were shown and how far they were from the sound.
- `screenshot`: Print for a part or all of the screen, Shift+Print for all of it, and Alt+Print for the window
  in front. The picture goes into `~/Pictures` and to the clipboard.
- `xdg-open`: opens a file with the program for its kind, and an address with the browser. Without one, it shows
  the address with a QR code for the camera of a phone, also in a terminal. This is how programs log in, such as
  `yawl`.
- `disks`: partitions, formats, passphrases, checks, and images of disks. It asks `volumes` what is there, and
  lets `parted`, `mkfs`, `cryptsetup`, and `dd` do the work. Whoever erases a disk has to type its name first.
  What the system runs from cannot be changed.
- `software`: finds, adds, and removes programs for Linux with `linux`, and lists the packages of the system.
- `system-monitor`: processes, how busy the computer is, and the services of `systemctl`.
- `logs`: the messages of all services and of the kernel, with a search.
- `calendar`: a month and its events, in a file with the format of all calendars (iCalendar). What Ristux does
  not know in a file of others stays in it.
- `clocks`: alarms, timers, a stopwatch, and the time in other places.
- `notes`: each one is a Markdown file in `~/Notes`, and saves itself.
- `archives`: looks into archives, unpacks them with `tar` and `unzip`, and makes new ones.
- `calculator`, `characters` with signs that no keyboard has, and `disk-usage`, which shows which directories
  take the room.

## Windows and shortcuts

- **Workspaces** have their own windows. There are four, or as many as the settings say. `Super` with a
  digit shows one, `Super+Shift` with a digit takes the window along, and so does a window that the
  mouse holds. Dialogs stay with their window, and nothing takes the user to another workspace unasked.
- **Windows can share a workspace** instead of lying above each other: the first one has the left side,
  and the others are below each other on the right. `Super+T` changes it for one workspace, and the
  settings for all. `Super` with an arrow or the mouse gives a window another place, and
  `Super+Ctrl` with `+` or `-` another share. Dialogs and windows of a fixed size stay above.
- **Places are worked out anew before each picture** (`spaces.rs`), from what windows there are. So
  nothing that opens, closes, or hides a window has to think of the others.
- **Shortcuts are lines in the settings:** `super+e = run files`. The combination comes first, so none can
  have two meanings, and `none` gives one back to the programs. A letter means the key that types it.
  On keyboards without Latin letters, or with signs where others have digits, a key also has the meaning
  that it has on a keyboard from the US. `programs/settings/src/shortcuts.rs` has the usual ones.
- **Up to three panels,** with the parts and the order that `parts` in the settings says. Each is a
  process of its own. Only the first one tells of sticks and updates.
- **The magnifier** (`Super` with `+` and `-`) draws the screen as always, but into memory, and shows the part
  around the pointer larger. The pointer stays where it would be without it, so it reaches every edge.
  It also works while the screen is locked.
- **Sticky keys:** Shift, Ctrl, and Alt count for the next key when they are pressed alone, and until they
  are pressed again after the second time. The compositor does this, so all programs have it.
  Super alone still opens the launcher.

## The look

- **Shadows and round corners** belong to the compositor, so all windows have them, also those for Linux
  that let the desktop draw their frame. A shadow is one small picture whose middle row and column repeat.
  So it costs only the pixels around the window, and nothing for its size.
  The shadow of the active window is larger. A thin line at the edge separates dark windows on dark ones.
- **Windows that touch the edges of the screen have neither,** and `shadows` and `rounding` in the settings
  turn them off.
- **The background** has two soft lights over its colors, one of them in the accent color. They are
  drawn once, and `lights = no` leaves the plain colors.
- **More choices in the settings:** the side of the buttons in titles, whether a click or the pointer
  chooses a window, the speed and size of the pointer, the mouse for left-handed people, and the date in the
  panel.

## Programs that use the desktop

`$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY-control` is a socket with lines of text, for `screen` and what else
wants to see or use the desktop for the user. `programs/desktop/src/control.rs` has the requests.
[agents.md](agents.md#7-the-desktop-for-models) says what it is for and who may use it.

- Programs describe themselves with a small protocol of our own (`programs/window/describer.xml`): the
  compositor asks a window, and the program answers with one line for each thing. The toolkit does it for
  all of ours. A button is `chosen` if it has the color for that or a check mark, and one that has only an
  icon gets its name from `Element::label`. A screen reader could use the same.
- `screen-asker` asks the user, and `assistant` shows the steps of a model. Only the desktop can start them,
  because they are above all windows.

## Wi-Fi

- **The panel shows how strong the network is,** and a click opens the page in the settings.
- **The page lists the networks,** joins them, forgets them, and turns the radio off. The service `wifi`
  does the work and keeps the passwords. Everybody at the computer may ask it, so no password of the user is
  needed. [drivers.md](drivers.md) has the chip and its limits.

## Languages

The desktop and the installer speak English, German, Spanish, and French.

- **English is in the programs,** and is the key for the other languages: `tr!("Log out")`, or
  `tr!("{} of {}", a, b)` with values. What has no translation shows in English.
- **`programs/language/texts/` has a file for each language,** with an English line and its translation
  in turn. A test of the crate reads the sources and names every text that a file lacks or has too
  much. For another language, add its file and a line in `LANGUAGES`.
- **Each user can choose one in the settings,** and open windows change at once. The desktop puts it
  into `LANG` for what it starts, so programs for Linux use it if they have it.
- **`/etc/locale.conf` is for everybody else,** and for the login. `localectl set-locale LANG=es_ES.UTF-8`
  sets it, and so does the installer. Logins in terminals and through SSH get it as `LANG`.
- **Commands speak English,** because scripts and agents read what they say.

## The size of the screen

- **The settings offer what the screen can do,** which the desktop tells every program with `wl_output`.
- **A new size is a trial at first,** because it can leave the user without a picture. The settings write it
  as `try` and ask. Without an answer in 15 seconds they take it back, and if they cannot, the desktop
  goes back after 20. A trial never counts at the start of a session.
- **Each user has a size,** as `size` in `[screen]`. Without one, the screen stays as it is.
- **Text does not grow with it.** On a large screen with many pixels, the size of the text in the settings
  makes everything larger.

## What is missing

- **The screen:** one monitor. Its size can only be changed with the chips in
  [drivers.md](drivers.md#sizes-of-the-screen), and with others than Intel's, moving pictures can tear.
- **Programs:** films in our own player with anything but H.264, and music in Opus. Firefox plays both, and
  shows PDF files. There is no program for backups or for recording sound; `rsync` and `arecord` do it in a
  terminal.
- **For programs for Linux:** microphones, scaling, input methods, and
  windows of X11.
- **Typing** Chinese, Japanese, and Korean takes input methods. Text from right to left is not laid
  out yet.
- **Languages:** Firefox stays in English until one adds its language in its own settings.
- **Accessibility:** a screen reader. What windows show can be asked already.
- **Customising:** panels at the left and right side, and parts of panels from others.
- **Pulling things:** a picture of what is pulled.

## Tests

`desktop_check` holds the desktop to limits for memory, start, and the time from a key to the screen, and
makes sure that nothing is drawn while nothing changes. `desktop_check speed` says how many pictures a program
can show, and what they cost. `paint_check` compares what the GPU draws with what the CPU draws, also after
errors, and `paint_check speed` measures both. The scenarios for `scripts/quick_fixture.sh` are
`desktop`, `window` with the login, `spaces` for tiles and workspaces, `shell`, `settings`, `apps`,
`writing`, `links`, `screenshots`, `music`, `screen-use`, `sizes`, and `wifi`. `scripts/check_keymaps.py`
compares the description of the keys with `libxkbcommon`.
