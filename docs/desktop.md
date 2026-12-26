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

All of what follows is built, apart from [what is missing](#what-is-missing).

## The parts

```
 programs:   terminal   files   settings   panel   launcher   ...
                 \        |        |         |       /
                  Wayland, over a socket in $XDG_RUNTIME_DIR
                                   |
 compositor: windows, input, what goes where          (one for each session)
             a list of shapes and pictures  ->  renderer: CPU now, GPU later
                                   |
 seat:       starts the compositor as the user, and gives it the screen, keyboard, and mouse
                                   |
 kernel:     /dev/dri/card0     /dev/input/event*     /dev/tty1 ... tty8
```

Each line only knows the one below it. The kernel knows nothing about windows.

## Decisions

- **The screen is a DRM device**, `/dev/dri/card0`, with the calls of Linux for modes and simple
  buffers, as its driver `simpledrm` has them for the screen that the firmware set up. Programs
  draw into ordinary memory, and the kernel copies what they say has changed.
  - The memory of the card is never mapped into a program. So the kernel can take the screen away
    at any time without asking, and a desktop that hangs cannot keep anybody from a terminal.
  - Reading that memory is very slow. A program with a copy of its own does not have to.
  - The driver for Intel gets the same calls, with more modes and real page flips. The compositor
    does not change.
  - Compositors in Rust from elsewhere use these calls, too.
  - `/dev/fb0` would be less work, but none of this is possible with it.
- **Virtual consoles as on Linux.** `/dev/tty1` to `tty6` are terminals, and the desktop is on
  `tty7`. `Ctrl+Alt+F1` to `F8` switch, and among terminals also `Alt+F1` to `F6`; so does `chvt 7`. On a Mac with QEMU, that is
  Fn+Control+Option+F7. The kernel
  handles these keys before any program sees them, also when one has grabbed the keyboard.
  `/dev/tty0` is the one in front. Only the first terminal has a login from the start; the others
  get theirs when somebody goes there.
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
  with the stable protocols `xdg-shell`, `layer-shell` for panels, and `wl_shm` for pictures.
- **The memory of programs is read, never mapped.** A program can cut off a file at any time, and
  whoever has it mapped then dies. So `pread` copies the parts that are new, and the program gets
  its buffer back at once. A graphics card needs such a copy, too.
- **A list of what is on the screen** is made for each picture and compared with the last one. Only
  what differs is drawn, and nothing at all while nothing changes.
- **Panel, launcher, and notifications are ordinary programs** that the compositor starts, and
  starts again when they crash. After five crashes in a row, a program stays away.
  - They use `wlr-layer-shell` for their places, `wlr-foreign-toplevel-management` for the list
    of windows, and `ext-workspace` for the workspaces, as on other compositors. Only programs that
    the compositor starts itself, over a connection of their own, find these. Any other program could cover the screen, take the
    keyboard, ask for a password, and read the titles of all windows.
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
  setting for screens with many small pixels. The titles of windows do not follow yet.
- **Messages at the corner of the screen** come over a socket beside the one for windows, as a few
  lines of text (`programs/shell/src/notices.rs`). The compositor holds it, and starts `notices` when
  one arrives; the program ends with the last message. So nothing runs while there are none, and a
  message is not lost when several come at once. `notify-send` works as on other systems, where it
  uses D-Bus, which Ristux does not have. Programs in a terminal use the sequences `OSC 9` and
  `OSC 777`, which also work over SSH. They are shown when the window is not in front.
- **No program can see the screen.** For a picture of it, the compositor draws everything once more
  without the pointer, and gives that to `/bin/screenshot`, which it starts itself when the user
  presses the key. The picture is in memory that only this program gets. While the screen is locked,
  the key does nothing.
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

## Steps

Each one works alone, has its tests, and leaves a system that can be used.

1. **Virtual consoles.** Done. Six terminals, each with its own grid, line editing, and session.
   *Check:* a program that writes to one in the background shows nothing on the others, and
   signals and hangups reach only their own session.
2. **The screen for programs.** Done: `/dev/dri/card0`, input that follows the console in front,
   and `/bin/seat`, which gives both to a session.
   *Check:* a test program draws a picture that a screenshot confirms, the terminal comes back
   unchanged, and it also does so when the program is stopped, hangs, or is killed.
3. **The compositor** with one program, then windows, pointer, keyboard layouts, and the clipboard.
   Done: `/bin/desktop`, in `programs/desktop`. The description of the keys is made from the tables of the kernel, and
   `scripts/check_keymaps.py` compares both with `libxkbcommon`.
   *Check:* limits for memory, for the time from a key to the screen, and that nothing is drawn
   while nothing changes.
4. **The terminal** of the desktop, with fonts that scale. Done: `/bin/terminal`, in
   `programs/terminal`. It has 10,000 lines of history, marks words and lines, tells programs about
   the mouse, and changes the size of its text. The desktop starts on `/dev/tty7`, after the name
   and the password. `Ctrl+Alt+T` and `Super+Enter` open a terminal.
   *Check:* `scripts/quick_fixture.sh window`.
5. **A toolkit, and with it the panel, launcher, settings, and files.** Done, in `programs/shell`:
   - `panel`: programs and their windows, the network, the volume, a calendar, and turning off. A
     click shows or hides a window, and the right button opens another one.
   - `launcher`, with the Super key: programs, commands for a terminal, and ending the session.
   - `settings`: colors, sizes, the background, the panel, the mouse, the keyboard, and sound. The
     pages for the network, the firewall, users, date and time, and updates belong to the whole
     computer. The program has no rights for them: it shows the commands that it wants to run, asks
     for the user's password, and gives it to `sudo`. So a terminal can do all of it as well, and
     nothing else has to be trusted. New passwords go to `passwd` through a pipe, because everybody
     can see the words of a command.
   - `files`: copies, moves, renames, and deletes, with a trash as other desktops have it.
   - `pictures`: PNG and JPEG files, and the arrow keys for those beside it.
   - `editor`: text and code with colors, what was looked for marked everywhere, and as many steps
     back as somebody wants. It notices when another program has changed the file: without changes
     of the user it reads it again, and asks otherwise. Agents and people often work on the same file.
   - `calculator`, which calculates while somebody types. The launcher does so, too.
   - `player`: MP3, AAC, ALAC, FLAC, Vorbis, and WAV, with the decoders of Symphonia, which are in
     Rust. `player --no-window FILE` plays in a terminal. Videos open in Firefox, because there are no
     such decoders in Rust for what most of them use.
   - `screenshot`: Print for a part or all of the screen, Shift+Print for all of it, and Alt+Print for
     the window in front. The picture goes into `~/Pictures` and to the clipboard.
   - `xdg-open`: opens a file with the program for its kind, as on other systems, and an address
     with the browser, which is Firefox for Linux. Without one, the address appears with a QR code for
     the camera of a phone: in a window on the desktop, and as text in a terminal without one.
     This is how programs log in, such as `yawl`.
   *Check:* `scripts/quick_fixture.sh shell`, `settings`, `writing`, `screenshots`, and `music`, and the panels in `desktop_check`.
6. **The way in.** Done: a login with windows, the desktop while trying the system from a stick, and
   the question of the installer what comes first.
   *Check:* `scripts/quick_fixture.sh window`, and `scripts/check_install.py uefi` and `cancel`.
7. **Finishing.** Done: a preview of where a window goes, titles that grow with the text, `quiet` for messages, a
   button for the installation on the live desktop, pulling files between windows, a lock for the screen, messages at the corner of the screen, the shapes of the pointer (`wp_cursor_shape_v1`), and
   windows that fill half of the screen, with Super and an arrow, or when they are pulled to its
   edge.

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
  *Check:* `scripts/quick_fixture.sh spaces`.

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

## What is missing

- **Until there is a driver for the display:** one resolution, chosen by the firmware, one monitor, and
  moving pictures can tear.
- **Programs:** an own player for videos, and music in Opus. Firefox plays both.
- **For programs for Linux:** microphones, scaling, input methods, and
  windows of X11.
- **Typing** Chinese, Japanese, and Korean takes input methods. Text from right to left is not laid
  out yet.
- **Languages:** Firefox stays in English until one adds its language in its own settings.
- **Accessibility:** a screen reader.
- **Customising:** panels at the left and right side, parts of panels from others, and the look of the frames
  of windows.
- A picture of what is pulled.

The CPU draws everything, because every PC, virtual machine, and rescue system can do that, because QEMU
has no Intel GPU to test with, and because 3D is more work than all the rest together.
