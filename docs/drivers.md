# Drivers

Ristux should start on an ordinary x86-64 PC and find everything in it, without questions.
This document says which devices work and how the drivers fit together.
[roadmap.md](roadmap.md#computers) has what comes next.

## Rules

- **One table.** Every driver says which devices it is for, by class or by number, and the
  kernel goes through all buses once and starts what fits. No other place knows the names
  of drivers.
- **All devices, not the first one.** Two network cards, three disks, and four keyboards
  work at the same time, and devices can come and go while the system runs.
- **Standards first.** A driver for a class (AHCI, NVMe, xHCI, HID, USB audio, HD Audio)
  serves hundreds of products. Drivers for single chips are only written where there is no
  class, which is mainly the case for Ethernet.
- **Nothing is silent.** `/proc/devices.txt` has a line for every device: its numbers, its
  driver, and whether it works, or why it does not. The names come from the list of the PCI
  ID project in `/usr/share/misc/pci.ids`. `lspci`, `lsusb`, `lsblk`, and the
  installer read it. A device without a driver is named there, too.
- **A bad device is not a bad system.** A driver that gets nonsense from its device gives up
  on it with a message. It never panics, and it never waits without a limit.
- **Tested in QEMU where QEMU has the device**, with a scenario in
  `scripts/quick_fixture.sh`. Where it has not, the driver is as close as possible to one
  that is tested, and this document says that it is untried.
- Firmware files that only the maker can read and change are not part of the system. Wi-Fi and
  Bluetooth chips need them, so they come as packages of their own, such as `wifi-firmware-intel`, and
  everything else works without them. `scripts/fetch_firmware.sh` gets the unchanged file with its license.

## Devices

| Kind | Devices | In QEMU | State |
| --- | --- | --- | --- |
| Disks | SATA (AHCI) | yes | Works |
| | NVMe, with sectors of 512 bytes | yes | Works |
| | USB sticks, disks, and card readers (bulk-only transport), with sectors of 512 bytes | yes | Works |
| | SD cards and eMMC (SDHCI), up to 50 MB/s | yes | Works |
| | VirtIO | yes | Works |
| Ethernet | Realtek RTL8111/8168 | no | Works for revision 15; others are missing |
| | Realtek RTL8125 (2.5 Gbit/s) | no | Missing |
| | Intel 8254x, 82574, I217 to I219 (`e1000`, `e1000e`) | yes | Works |
| | Intel I210, I211, I350, 82576 (`igb`) | yes | Works |
| | Intel I225, I226 (`igc`, 2.5 Gbit/s) | no | Written from the datasheet, never tried |
| | USB adapters: CDC Ethernet (ECM) | yes | Works |
| | USB adapters and phones: CDC NCM | no | Written from the specification, never tried |
| | VirtIO | yes | Works |
| Wi-Fi | Intel `8086:54f0` with the radio of the Wireless-AC 9560 | no; the kernel plays the chip | Works with WPA2 and at most 54 Mbit/s. Other chips of Intel need their own firmware and were never tried. |
| Input | PS/2 keyboards | yes | Works |
| | USB keyboards, mice, tablets, and media keys by their report descriptors | yes | Works |
| | PS/2 mice and touchpads that act like one | yes | Works |
| Sound | USB audio, class 1 | yes | Works |
| | USB audio, class 2, and devices with a clock of their own | no | Written from the specification, never tried |
| | Intel HD Audio, for speakers, headphones, and microphones | yes | Works |
| Screen | The framebuffer that the firmware sets up | yes | Works |
| | Other sizes: the adapter of QEMU and Bochs | yes | Works |
| | Other sizes: Intel N-series (Alder Lake-N), one monitor with HDMI at the first two ports | no | Written after the driver of Linux. It ran on the target, but nobody has looked at its TV yet. |
| GPU | Intel N-series (`8086:46d4` and its relatives): 3D, copies, and both engines for video | no | Works; tried with KVM on the target, which gave its real GPU to Ristux |
| Power | Power button, power-off, restart | yes | Works, unless only bytecode describes the button |

What QEMU has is tested there. These have also run on a real computer, the
[mini PC](roadmap.md#the-target-machine) with an Intel N150: SATA (only reading), a USB stick, the Realtek
cards, Wi-Fi, USB keyboards and mice with wireless receivers, USB audio, the framebuffer, other sizes of
the screen, restart, and the variables of UEFI.

Missing: Bluetooth (firmware), Wi-Fi with other chips, sound over DisplayPort, several monitors, DisplayPort, and
other sizes with other graphics chips (all need more drivers for them), touchpads on I2C, battery, lid, and
suspend (all need an interpreter for the programs in the ACPI tables), cameras, printers, gamepads, and
disks with sectors of 4 KiB.

### The GPU

`kernel/src/drivers/gpu/` gives the engines to programs, without any firmware. It never decides whether
Ristux starts: `gpu=off` turns it off, and `/dev/dri/renderD128` only exists once every engine has done a
first job.

- **Linux's interface `xe`**, and not the older `i915`: programs say themselves what is at which address, and
  what waits for what, so the kernel need not look into their commands. Mesa has both for this chip.
- **The kernel plans the work itself** (execution lists) instead of leaving that to the firmware GuC. The most
  urgent queue comes first and interrupts others, and those that are as urgent take turns of 10 ms.
- **Every program has addresses of its own**, with tables of 4 levels. Memory goes away only when no work is
  left that could use it.
- **A queue that gets nowhere for 5 seconds is given up**: its engine starts again, `BAN` tells the program,
  and others go on. An engine that cannot leave a program within 0.7 seconds starts again, too.
- The engines sleep after 60 ms without work, and run at full speed otherwise.
- **The display does not look into caches.** Memory for the screen is not cached (`WC`), or the kernel writes it
  back. Pictures in tiles stay black unless `0x42084` says that they have no page table of their own.

`gpu_check` tries all of it, also errors and hangs, on a computer that has the GPU. `gpu_check speed` measures
how long handing in work takes.

### The first target

The SOYO M4 Mini needs AHCI, Realtek RTL8168 revision 15, and xHCI. Its headphone jack is a USB
audio chip (`0573:1573`, class 1, full speed), and its Intel HD Audio only leads to HDMI. It also has
an SD host controller for eMMC, which is empty.

## How they fit together

### Finding devices

```
struct Driver {
    name: &'static str,
    kind: Kind,              // Disk, Network, Sound, Input, Usb
    matches: &'static [Match], // by class, or by vendor and list of numbers
    start: fn(&PciDevice) -> Result<Started, &'static str>,
}
```

`drivers::DRIVERS` is the table. `drivers::devices` keeps what was found, for
`/proc/devices.txt`: bus, address, numbers, class, driver, name of the device in `/dev` or
of the interface, and state.

USB devices are found by the thread for ports and go through a second table, by
class of the interface. One device can have several, such as sound and buttons.

### Disks

A disk is a `Box<dyn Disk>`: read and write whole sectors, flush, number of sectors, name of
the product. `storage::block` keeps a list of them with their own cache each. The names are
those of Linux: `sda`, `nvme0n1`, `mmcblk0`, `vda`, with partitions `sda1` and `nvme0n1p1`.
USB disks are `sda` and so on like those on SATA, and can go away: then every access gives
`EIO`.

`root=PARTUUID=` looks at all disks, so the order in which they are found does not matter. A
live system started from `rootdisk` shows the disks but mounts none by itself, and they are
protected against writing until root allows it with `BLKROSET`.

### Network

`net::links::Links` holds the cards: `eth0`, `eth1`, and so on. Each has its own addresses, DHCP
for IPv4, and what routers announce for IPv6. Root can add addresses and routes, turn a card off, or
let DHCP decide again: with `ip` until the next start, and with `/etc/network/interfaces` and `ifup`
for good. `init` runs `ifup -a`. USB adapters that are plugged in later get their address by DHCP.
Answers leave through the card where the question came in, and without its cable a card is the last
choice. [kernel.md](kernel.md) says how the way of a packet is chosen. A card is a `Box<dyn Card>`: address,
link, transmit, receive, and interrupts. USB adapters are the same to the network as any other
card.

### Wi-Fi

- **The kernel moves frames, and a program decides.** `drivers/wireless/` starts the chip, listens for
  networks, stays on a channel, encrypts, and passes on what comes. Which network to join, the password,
  and the login with the access point are the matter of the service `wifi` ([services.md](services.md)),
  so nothing that computes with a password is in the kernel. They talk through `/dev/wifi`
  ([abi.md](abi.md)). When the program ends, the radio goes off.
- **The crate `wireless/` has all formats**: the frames in the air, the file with the firmware, and its
  commands. It touches no hardware, so its tests run on the host. The kernel reads what strangers send only
  with it.
- **A network that is joined is a card** with the name `wlan0`, and the rest of the network does not know the
  difference. With the same cost, a cable is preferred.
- **The firmware tells which versions of its commands it wants.** If one differs from what is written
  here, the driver does not start, instead of sending something with another meaning.
- **It is slow for Wi-Fi.** Frames go one by one with the speeds of 802.11a and g, up to 54 Mbit/s. The target
  loaded 2.3 MB/s. More needs 802.11n and ac: several frames at once, and wider channels.
- **WPA2 with a password, or open networks.** WPA3, networks of companies with user names, and access points
  of our own are missing. The login ignores repeated messages (KRACK), and frames that are
  older than the last one, not encrypted, or put together from different ones are dropped.

The chip does not forgive some mistakes, which only the target shows. It crashes when a queue is removed
that still has frames, and when a network is removed whose reserved time on the channel has not been
cancelled. The counters of its rings go up to 65535, also when the ring is shorter. The header before a
frame has 4 bytes, and that of all other commands 8.

QEMU has no such chip. With the boot option `wifi=test`, `standin.rs` plays one, with three access points.
It uses the same rings in memory, so `scripts/quick_fixture.sh wifi` checks all but the registers and the
firmware itself. The login with a password is checked on the host, against an access point in the tests of
`programs/wifi`.

### USB

`xhci` knows only the controller. Above it:

- `usb::pipe` queues transfers. Each has a buffer that belongs to the pipe until the transfer
  has ended, also if the device goes away meanwhile.
- `usb::device` gives a device its address, reads its descriptors, runs its requests, and opens
  pipes. `revive` makes a pipe usable again after an error.
- `usb::hub` finds what is plugged in, chooses the first configuration that some driver knows,
  and starts the drivers for its interfaces. They are in the table `usb::DRIVERS`: `hid`,
  `ethernet`, and `storage`.

Two threads serve all controllers. One handles events: it ends transfers and commands, runs the
listeners of pipes, and never waits. The other one owns everything that is plugged in. It sets
devices up, removes them, and revives pipes for drivers that ask for it in `Attached::tend`, so
it may wait. Before threads run, whoever waits for a device looks for the events itself; that is
how the root can be on a USB disk. `mount_root` gives such a disk 10 seconds to show up.

When a device is unplugged, its pipes are closed first. Whoever waits for one gets an error, and only then
its drivers are told to `detach`. A disk disappears from `/dev`; what is mounted from it gives errors until
`volumes.service` or somebody else unmounts it. Hubs of USB 3 follow the specification, but QEMU has none to
try. Requests that a device does not answer end after a second, and those to a disk after 20.

### Input

Every driver reports events with the numbers of Linux (`EV_KEY`, `KEY_A`). They go to the
console, which turns them into characters with the keyboard layout, and to
`/dev/input/eventN` with the format of Linux, for programs that want to know when a key is
released, or where the mouse is. A program that asks for it with `EVIOCGRAB` gets the events of a
device alone, and the console gets none. `/proc/bus/input/devices` lists all of them.

USB keyboards say in their report descriptor what each bit means, so media keys and unusual
layouts work without a list of products. The kernel repeats keys that are held. Not done: the
lights of keyboards, and gamepads.

### Sound

Programs open `/dev/dsp`, the interface of OSS: set rate, format, and channels with `ioctl`,
then `write` samples. It is small and needs no library, while that of ALSA is only documented
by its C library. The kernel converts the rate and mixes all programs, so nobody blocks the
sound for others. `/dev/mixer` has the volume. Programs for Linux get there through ALSA; see
[linux.md](linux.md).

One thread mixes everything, about 20 ms before it is heard. A driver only implements `Player`
or `Recorder` in `kernel/src/sound/`: it takes or gives periods of some milliseconds, and says how
many frames still wait. This thread and the one for events of USB have real-time priority, so
busy programs cause no gaps. A card that does not go on for 3 seconds gives its programs `EIO`,
and one that was unplugged `ENODEV`, unless they did not choose a card: then they go on with
another one. The members of the group `audio` can play and record.

HD Audio chips describe themselves as a graph of converters, mixers, and jacks. The driver finds
the ways through it, so it has no list of products either. Not done: S/PDIF, more than
two channels, and chips that need secret settings of the maker of the computer.

**Sound over HDMI** needs two drivers. The codec is a part of the graphics chip and only answers when
`screens/intel/sound.rs` has given it power and a clock. The same file opens the way into the picture and says
which port has a monitor with sound, and `hda/monitor.rs` leads the stream there and describes it to the monitor.
The codec goes on with silence between two sounds, because TVs need a moment for each start. With
`hdmi=stand-in`, a codec made of software takes the place of the real one: it lets sound through only when it
was told everything. It is for tests, and works with every controller for HD Audio.

The commands are those of Linux: `aplay`, `arecord`, `amixer`, and `speaker-test`. The output is chosen
without asking: a headphone jack that is plugged in, then a TV, then USB, then speakers, then a smaller monitor
with sound. The settings of the desktop can choose another one (`[sound]` in `desktop.conf`), which the panel
tells the kernel. What plays moves along.

## Sizes of the screen

- **The start never depends on a driver.** The picture stays as the firmware has set it up until a
  program asks for another size, so a mistake cannot take the picture from somebody who starts the
  computer. After a change that does not work, the driver puts the old size back.
- **`kernel/src/drivers/screens/` has the list of sizes**, from the EDID of the monitor, and a driver
  for each chip. A driver gives the EDID, says which sizes it can send, and changes to one. The crate
  `monitor/` understands EDIDs and calculates the numbers for chips. It touches no hardware, so its tests
  run on the host, with the EDID of a real TV and the registers that Linux had set for it.
- **There is one size for all consoles.** Text gets as many rows and columns as fit, and programs hear
  of it with `SIGWINCH`. Only a program on the console in front can change it.
- **The Intel driver changes only what it must.** The voltages of the port and the share of the chip's memory
  stay as the firmware has set them, because they depend on the board. If the monitor already gets the
  wanted times, and only the picture was enlarged, just the picture changes. A picture of our own is in
  ordinary memory, in pages from anywhere, which stay for the next size.
- **A cable that is plugged in again** makes the driver ask the monitor again, and send the size once
  more. TVs forget how a fast picture is sent when they are off.
- **It needs one monitor with HDMI or DVI** at the first or second port, and takes no size whose clock
  is above 594 MHz or between 500 and 533 MHz, which the chip cannot make.
- **The Intel chip reads the pictures of programs itself** (`intel/flips.rs`), from the pages where they were
  drawn. It does not look into the caches, so the kernel first writes back the lines of what is new. The
  interrupt for the end of a picture comes with those of the GPU; without it, the kernel calculates when to
  look. A picture that is not at the start of its memory is copied.
- **`intel-display=cold`** starts the display of the target without firmware, for tests in a virtual machine
  that has the real chip (`intel/cold.rs`).

## Screen and power

The kernel has a terminal, the crate `terminal/`, which only changes a grid of characters.
`kernel/src/console/` shows it. A thread draws what has changed, at most every 12 ms, so a program with much
output does not wait for the screen. Messages from before this thread runs, panics, and the report of
Ctrl+Scroll Lock are drawn at once.

The font is Spleen, in four sizes from 8x16 to 32x64. `scripts/make_console_font.py` turns new
versions into the files in `kernel/fonts/`. The largest size that leaves 80 columns and 40 lines
is used. The boot loader sets the mode of the screen: with BIOS the one that the monitor prefers,
and with UEFI 1920x1080 if there is one, because firmware often does not say what it prefers.

The power button is an event of ACPI with an interrupt of its own. The kernel then asks `init` to
turn the computer off, which ends all programs first. Computers that only describe their button
in ACPI bytecode need an interpreter for it, which Ristux does not have. The first target has the
simple kind.

## SD cards and eMMC

`drivers/sdhci.rs` has the controller, the cards, and the chips, because they share almost all
commands. It uses DMA with a list of addresses (ADMA2) if the controller has it, and copies the
data itself otherwise. The faster modes need 1.8 V and a search for the right moment to sample,
which differs between controllers, so they are left out: cards run at 25 MB/s and chips at 50.

A thread looks once a second whether a card was put in or pulled out, and asks the one inside for
its address, because it could be another one. A disk belongs to one card only: what still uses a
card that was pulled out gets errors, also when it is put in again. Each write waits until the
card has stored it.

## Tests

The scenarios for `scripts/quick_fixture.sh`:

| Scenario | What it does |
| --- | --- |
| `disks` | Starts from NVMe, and tests disks of each kind side by side |
| `sd-cards` | A large card, a small one behind a controller without DMA, and a chip with 8 lines; pulls a card out while it is used |
| `cards` | A network card of each kind that QEMU has, also after their cables were unplugged |
| `usb`, `input` | Keyboards and mice behind hubs, and the devices of old PCs |
| `sticks`, `adapter` | Pulls disks out while they are written, and has no network but a USB adapter |
| `wifi` | The chip that the kernel plays |
| `hdmi` | Plays through a stand-in for the codec of a graphics chip, which is silent after any mistake |
| `sound` | Plays on three cards. `scripts/check_tone.py` finds gaps of a few samples in what QEMU has heard |
| `display` | Shows pictures of programs. `display_check speed` measures how evenly they come |
| `screen`, `sizes`, `poweroff-button` | Compares a picture of the screen with the font, changes its size, and presses the button |
