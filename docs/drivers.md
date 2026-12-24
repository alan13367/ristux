# Drivers

Ristux should start on an ordinary x86-64 PC and find everything in it, without questions.
This document says which devices that takes, how the drivers fit together, and in which
order they are written. [roadmap.md](roadmap.md) has the plan for the whole system.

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
- No firmware files that only the maker can read and change. This rules out Wi-Fi and
  Bluetooth chips for now, all of which need them.

## Devices

| Kind | Devices | In QEMU | State |
| --- | --- | --- | --- |
| Disks | SATA (AHCI) | yes | Done |
| | NVMe, with sectors of 512 bytes | yes | Done |
| | USB sticks and disks (bulk-only transport) | yes | 3 |
| | SD cards and eMMC (SDHCI) | yes | 6 |
| | VirtIO | yes | Done |
| Ethernet | Realtek RTL8111/8168 | no | Done for revision 15; others 2 |
| | Realtek RTL8125 (2.5 Gbit/s) | no | 2 |
| | Intel 8254x, 82574, I217 to I219 (`e1000`, `e1000e`) | yes | Done |
| | Intel I210, I211, I350, 82576 (`igb`) | yes | Done |
| | Intel I225, I226 (`igc`, 2.5 Gbit/s) | no | Written from the datasheet, never tried |
| | USB adapters: CDC Ethernet and NCM | yes | 3 |
| | VirtIO | yes | Done |
| Input | PS/2 keyboards | yes | Done |
| | USB keyboards (boot protocol) | yes | Done |
| | USB keyboards, mice, and media keys by their report descriptors | yes | 3 |
| | PS/2 mice and touchpads that act like one | yes | 3 |
| Sound | USB audio, class 1 and 2 | yes | 4 |
| | Intel HD Audio, for speakers and headphones | yes | 4 |
| Screen | The framebuffer that the firmware sets up | yes | Done; better text 5 |
| Power | Power button, power-off, restart | yes | Power-off done; the button 5 |

The numbers are the steps below.

Not planned yet: Wi-Fi and Bluetooth (firmware), sound over HDMI and other
resolutions (both need a driver for the graphics chip), touchpads on I2C, battery, lid, and
suspend (all need an interpreter for the programs in the ACPI tables).

### The first target

The SOYO M4 Mini needs AHCI, Realtek RTL8168 revision 15, and xHCI, which are done. Its
headphone jack is a USB audio chip (`0573:1573`, class 1, full speed), and its Intel HD
Audio only leads to HDMI. It also has an SD host controller for eMMC, which is empty.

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

USB devices are found by the thread of their controller and go through a second table, by
class of the interface. One device can have several, such as sound and buttons.

### Disks

A disk is a `Box<dyn Disk>`: read and write whole sectors, flush, number of sectors, name of
the product. `storage::block` keeps a list of them with their own cache each. The names are
those of Linux: `sda`, `nvme0n1`, `mmcblk0`, `vda`, with partitions `sda1` and `nvme0n1p1`.
USB disks are `sdb` and so on, and can go away: then every access gives `EIO`.

`root=PARTUUID=` looks at all disks, so the order in which they are found does not matter. A
live system started from `rootdisk` shows the disks but mounts none by itself, and they are
protected against writing until root allows it with `BLKROSET`.

### Network

`net::links::Links` holds the cards: `eth0`, `eth1`, and so on. Each has its own address, DHCP,
and ARP. There is no table of routes to set up. A packet takes the first card that fits, in
this order: one with a cable, one on the same network as the other computer, one that has the
address that the packet comes from. So answers leave through the card where the question came
in, and without its cable a card is the last choice. A card is a `Box<dyn Card>`: address,
link, transmit, receive, and interrupts. USB adapters are the same to the network as any other
card.

### USB

`xhci` knows only the controller. Above it:

- `usb::device` reads descriptors, chooses the configuration, and finds drivers for the
  interfaces.
- A driver opens pipes: control, interrupt, bulk, and isochronous. The thread of the
  controller queues and completes transfers; other threads wait for theirs with
  `sched::wait_for`.
- The drivers are `hub`, `hid`, `storage`, `ethernet`, and `audio`.

### Input

Every driver reports events with the numbers of Linux (`EV_KEY`, `KEY_A`). They go to the
console, which turns them into characters with the keyboard layout, and to
`/dev/input/eventN` with the format of Linux, for programs that want to know when a key is
released, or where the mouse is.

### Sound

Programs open `/dev/dsp`, the interface of OSS: set rate, format, and channels with `ioctl`,
then `write` samples. It is small and needs no library, while that of ALSA is only documented
by its C library. The kernel converts the rate and mixes all programs, so nobody blocks the
sound for others. `/dev/mixer` has the volume.

A sound card is a `Box<dyn SoundCard>` with a ring of periods that are played one after the
other. A driver only fills in what the thread for sound gives it. The commands are those of
Linux: `aplay`, `arecord`, `amixer`, and `speaker-test`. The output is chosen without asking:
a headphone jack that is plugged in, then USB, then speakers.

## Order

Each step ends with something that can be used, and its test in QEMU.

1. **The table, several disks, and NVMe.** Done. `scripts/quick_fixture.sh disks` starts a
   system on NVMe, and tests disks of each kind side by side with `disk_check`. `lspci` and
   `lsblk` name everything. USB controllers join the table with their step.
2. **Several network cards, and those of Intel and Realtek.** Done, except for the other
   chips of Realtek. `scripts/quick_fixture.sh cards` starts with a card of each kind that
   QEMU has. All get an address and transfer data, also after their cables were unplugged and
   plugged in again.
3. **USB as a layer of its own**, with HID, sticks, and Ethernet. *Check:* a keyboard, a
   mouse, a stick, and a network adapter behind one hub, unplugged and plugged in again
   while files are copied.
4. **Sound**, first USB, then HD Audio. *Check:* QEMU writes what is played into a file, which
   must have the right tone without gaps, also while all CPUs are busy.
5. **Screen and power.** Letters with a real font in the resolution of the screen, lines and
   blocks, 16 million colors, and the power button. *Check:* Yawl looks as on Linux.
6. **SD cards and eMMC.**

The installer uses each step as it comes. See [installer.md](installer.md).
