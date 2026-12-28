//! Turning the computer off and restarting it, and its power button, as described by the ACPI
//! tables.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::{
    acpi,
    arch::x86_64::{apic, instructions, interrupts, port, tsc},
    process,
    signal::Signal,
    sync::spinlock::SpinLock,
};

const REBOOT_MAGIC1: u32 = 0xfee1_dead;
const REBOOT_MAGIC2: u32 = 672_274_793;
const REBOOT_MAGIC2A: u32 = 850_722_78;
const REBOOT_MAGIC2B: u32 = 369_367_448;
const REBOOT_MAGIC2C: u32 = 537_993_216;

pub const LINUX_REBOOT_CMD_RESTART: u32 = 0x0123_4567;
pub const LINUX_REBOOT_CMD_HALT: u32 = 0xcdef_0123;
pub const LINUX_REBOOT_CMD_POWER_OFF: u32 = 0x4321_fedc;

/// Timer, buttons, clock and wake status: the bits that software may clear.
const PM1_STATUS_ALL: u16 = 0xc731;
/// The firmware has handed the power hardware to the operating system.
const ACPI_ENABLED: u16 = 1 << 0;
/// The power button, in the status and in the enable registers.
const POWER_BUTTON: u16 = 1 << 8;
const SLEEP_ENABLE: u16 = 1 << 13;
const SLEEP_TYPE_SHIFT: u16 = 10;
const SLEEP_TYPE_MASK: u16 = 0b111 << SLEEP_TYPE_SHIFT;

/// FADT flag: the reset register below works.
const RESET_SUPPORTED: u32 = 1 << 10;
/// FADT flag: the power button is a device that only bytecode describes.
const BUTTON_IS_DEVICE: u32 = 1 << 4;
const IO_SPACE: u8 = 1;
const PCI_RESET: u16 = 0xcf9;

/// I/O ports of the power hardware. Zero means that a port does not exist.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PowerPorts {
    smi_command: u16,
    enable_value: u8,
    /// Status registers, followed by enable registers of the same size.
    events: [u16; 2],
    event_length: u8,
    control: [u16; 2],
    general_events: [u16; 2],
    general_event_lengths: [u8; 2],
}

impl PowerPorts {
    fn event_blocks(&self) -> impl Iterator<Item = u16> {
        self.events.into_iter().filter(|block| *block != 0)
    }

    /// Takes the power hardware over from the firmware, and forgets all events. After that only
    /// `wanted` ones interrupt.
    fn take_over(&self, wanted: u16) {
        // SAFETY: the ACPI tables name these ports, and nothing else uses them.
        unsafe {
            let has_control = || port::inw(self.control[0]) & ACPI_ENABLED != 0;
            if self.control[0] != 0 && !has_control() && self.smi_command != 0 {
                port::outb(self.smi_command, self.enable_value);
                for _ in 0..300 {
                    if has_control() {
                        break;
                    }
                    tsc::delay_us(10_000);
                }
            }
            for (block, length) in self
                .general_events
                .into_iter()
                .zip(self.general_event_lengths)
            {
                let half = u16::from(length / 2);
                if block != 0 {
                    (0..half).for_each(|offset| port::outb(block + half + offset, 0));
                    (0..half).for_each(|offset| port::outb(block + offset, 0xff));
                }
            }
            for block in self.event_blocks() {
                port::outw(block + u16::from(self.event_length / 2), wanted);
                port::outw(block, PM1_STATUS_ALL);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Reset {
    port: u16,
    value: u8,
}

#[derive(Clone, Copy)]
struct Power {
    ports: PowerPorts,
    /// Values that mean "off" for the two control registers.
    off: Option<[u8; 2]>,
    reset: Option<Reset>,
}

static POWER: SpinLock<Option<Power>> = SpinLock::new(None);
static POWER_INPUT: SpinLock<Option<apic::Input>> = SpinLock::new(None);

/// Reads the tables at boot, so that a problem with them shows early.
pub fn init() {
    let Some(fadt) = acpi::table(b"FACP") else {
        crate::println!("Power: no ACPI power table, so the computer cannot turn itself off.");
        return;
    };
    let ports = parse_ports(fadt);
    let off = acpi::definition_blocks().find_map(find_off_state);
    if ports.control[0] == 0 || off.is_none() {
        crate::println!("Power: the ACPI tables do not say how to turn this computer off.");
    } else {
        crate::println!(
            "Power: ACPI control port {:#x}, off state {:?}.",
            ports.control[0],
            off.unwrap_or_default()
        );
    }
    *POWER.lock() = Some(Power {
        ports,
        off,
        reset: parse_reset(fadt),
    });
}

/// Listens to the power button. Needs working interrupts.
pub fn start() {
    let Some(fadt) = acpi::table(b"FACP") else {
        return;
    };
    let ports = match *POWER.lock() {
        Some(power) if power.ports.events[0] != 0 => power.ports,
        _ => return,
    };
    if acpi::read_u32(fadt, 112).is_none_or(|flags| flags & BUTTON_IS_DEVICE != 0) {
        crate::println!("Power button: this computer has a kind that is not supported yet.");
        return;
    }
    let irq = acpi::read_u16(fadt, 46).and_then(|irq| u8::try_from(irq).ok());
    let vector = interrupts::register(button_interrupt, interrupts::Owner::Named("power button"));
    let (Some(irq), Some(vector)) = (irq, vector) else {
        crate::println!("Power button: there is no interrupt for it.");
        return;
    };
    let mut input = POWER_INPUT.lock();
    // Nothing may interrupt before somebody listens.
    ports.take_over(0);
    *input = apic::route_power_irq(irq, vector);
    if input.is_none() {
        interrupts::unregister(vector);
        crate::println!("Power button: interrupt {} leads nowhere.", irq);
        return;
    }
    ports.take_over(POWER_BUTTON);
    crate::println!("Power button: ready, with interrupt {}.", irq);
}

/// Asks the first program to turn the computer off, because it can end the others first.
fn button_interrupt() {
    /// So many interrupts for nothing mean that something else holds the line.
    const PATIENCE: u32 = 10_000;
    static FOR_NOTHING: AtomicU32 = AtomicU32::new(0);
    let Some(power) = *POWER.lock() else {
        return;
    };
    let mut is_pressed = false;
    for block in power.ports.event_blocks() {
        // SAFETY: as in `take_over`.
        unsafe {
            if port::inw(block) & POWER_BUTTON != 0 {
                port::outw(block, POWER_BUTTON);
                is_pressed = true;
            }
        }
    }
    if is_pressed {
        FOR_NOTHING.store(0, Ordering::Relaxed);
        crate::serial_println!("Power button: pressed.");
        process::send_signal_from_kernel(process::INIT_PID, Signal::Pwr);
    } else if FOR_NOTHING.fetch_add(1, Ordering::Relaxed) == PATIENCE
        && let Some(input) = *POWER_INPUT.lock()
    {
        input.mask();
        crate::serial_println!("Power button: turned off, because its interrupt does not stop.");
    }
}

pub fn reboot_syscall(magic1: u32, magic2: u32, cmd: u32) -> Result<(), ()> {
    if magic1 != REBOOT_MAGIC1
        || !matches!(
            magic2,
            REBOOT_MAGIC2 | REBOOT_MAGIC2A | REBOOT_MAGIC2B | REBOOT_MAGIC2C
        )
    {
        return Err(());
    }

    match cmd {
        LINUX_REBOOT_CMD_POWER_OFF | LINUX_REBOOT_CMD_HALT => poweroff(),
        LINUX_REBOOT_CMD_RESTART => restart(),
        _ => Err(()),
    }
}

fn poweroff() -> ! {
    crate::println!("Powering off.");
    save_disk();
    instructions::disable_interrupts();
    crate::sched::halt_others();
    crate::console::draw_without_thread();
    let power = *POWER.lock();
    if let Some(power) = power
        && let Some(off) = power.off
    {
        turn_off(&power.ports, off);
    }
    crate::println!("This computer did not turn itself off. It is now safe to do it by hand.");
    halt_forever()
}

fn restart() -> ! {
    crate::println!("Restarting.");
    save_disk();
    instructions::disable_interrupts();
    crate::sched::halt_others();
    crate::console::draw_without_thread();
    let power = *POWER.lock();
    restart_now(power);
    crate::println!("This computer did not restart itself. It is now safe to do it by hand.");
    halt_forever()
}

/// Restarts the computer after an error of the kernel, so that a server is there again, and the next
/// start can tell what happened. `panic=SECONDS` says how soon, and 0 that it stays as it is.
/// Anything may be locked or damaged, so this uses as little as possible.
pub fn restart_after_panic() {
    /// Somebody may want to read the screen.
    const USUAL: u64 = 30;
    /// An error this soon after the start would come again and again.
    const SOON: u64 = 60 * 1_000_000_000;

    let wanted = crate::boot_config::value_without_lock("panic").and_then(|text| text.parse().ok());
    let is_soon = crate::time::uptime_nanos() < SOON;
    let seconds = wanted.unwrap_or(if is_soon { 0 } else { USUAL });
    if seconds == 0 {
        crate::drivers::watchdog::stop();
        return;
    }
    let seconds = seconds.min(3600);
    crate::console::write_fmt(format_args!(
        "This computer restarts in {seconds} seconds. `sudo dmesg` can show this again then.\n"
    ));
    tsc::delay_us(seconds * 1_000_000);
    restart_now(POWER.try_lock().and_then(|power| *power));
}

fn restart_now(power: Option<Power>) {
    // SAFETY: only this function still runs, and it needs no data of the kernel.
    unsafe { crate::memory::paging::clear_for_firmware() };
    if let Some(reset) = power.and_then(|power| power.reset) {
        // SAFETY: the firmware says that this write restarts the computer.
        unsafe { port::outb(reset.port, reset.value) };
        tsc::delay_us(100_000);
    }
    // SAFETY: the reset control of PC chipsets, then of the keyboard controller.
    unsafe {
        port::outb(PCI_RESET, 0x02);
        tsc::delay_us(50);
        port::outb(PCI_RESET, 0x06);
        tsc::delay_us(100_000);
        port::outb(0x64, 0xfe);
    }
    tsc::delay_us(100_000);
}

fn save_disk() {
    crate::fs::shut_down();
}

/// Returns only if the computer stays on.
///
/// ACPI also wants the firmware's `_PTS` method to run first. That needs an
/// interpreter for its bytecode, which Ristux does not have.
fn turn_off(ports: &PowerPorts, off: [u8; 2]) {
    let [control_a, control_b] = ports.control;
    if control_a == 0 {
        return;
    }
    // An event that is already pending would turn the computer on again.
    ports.take_over(0);
    // SAFETY: the ACPI tables name these ports, and nothing else uses them.
    unsafe {
        let value = |control: u16, kind: u8| {
            port::inw(control) & !(SLEEP_TYPE_MASK | SLEEP_ENABLE)
                | u16::from(kind) << SLEEP_TYPE_SHIFT
        };
        let value_a = value(control_a, off[0]);
        let value_b = (control_b != 0).then(|| value(control_b, off[1]));
        // The type first, then the same with the bit that starts it.
        for start in [0, SLEEP_ENABLE] {
            port::outw(control_a, value_a | start);
            if let Some(value_b) = value_b {
                port::outw(control_b, value_b | start);
            }
        }
    }
    tsc::delay_us(3_000_000);
}

fn parse_ports(fadt: &[u8]) -> PowerPorts {
    let byte = |offset: usize| fadt.get(offset).copied().unwrap_or(0);
    // The newer 12-byte address wins if it is set.
    let port = |offset: usize, newer: usize| {
        io_port(fadt, newer)
            .or_else(|| u16::try_from(acpi::read_u32(fadt, offset)?).ok())
            .unwrap_or(0)
    };
    PowerPorts {
        smi_command: acpi::read_u32(fadt, 48)
            .and_then(|value| u16::try_from(value).ok())
            .unwrap_or(0),
        enable_value: byte(52),
        events: [port(56, 148), port(60, 160)],
        event_length: byte(88),
        control: [port(64, 172), port(68, 184)],
        general_events: [port(80, 220), port(84, 232)],
        general_event_lengths: [byte(92), byte(93)],
    }
}

fn parse_reset(fadt: &[u8]) -> Option<Reset> {
    if acpi::read_u32(fadt, 112)? & RESET_SUPPORTED == 0 {
        return None;
    }
    Some(Reset {
        port: io_port(fadt, 116)?,
        value: *fadt.get(128)?,
    })
}

/// Reads a generic address, if it is a port other than zero.
fn io_port(fadt: &[u8], offset: usize) -> Option<u16> {
    let address = acpi::read_u64(fadt, offset + 4)?;
    let port = u16::try_from(address).ok()?;
    (fadt[offset] == IO_SPACE && port != 0).then_some(port)
}

/// Finds the `_S5` package in ACPI bytecode. It holds plain numbers, so this
/// needs no interpreter.
fn find_off_state(code: &[u8]) -> Option<[u8; 2]> {
    const NAME: u8 = 0x08;
    const PACKAGE: u8 = 0x12;
    code.windows(4)
        .enumerate()
        .filter(|(_, window)| *window == b"_S5_")
        .find_map(|(start, _)| {
            let before = &code[..start];
            if !before.ends_with(&[NAME]) && !before.ends_with(&[NAME, b'\\']) {
                return None;
            }
            let rest = code[start + 4..].strip_prefix(&[PACKAGE])?;
            // The top two bits count further bytes of the package length.
            let length_bytes = 1 + usize::from(*rest.first()? >> 6);
            let (count, items) = rest.get(length_bytes..)?.split_first()?;
            let (first, items) = read_small_number(items)?;
            let second = if *count >= 2 {
                read_small_number(items)?.0
            } else {
                0
            };
            (first < 8 && second < 8).then_some([first, second])
        })
}

fn read_small_number(code: &[u8]) -> Option<(u8, &[u8])> {
    let (kind, rest) = code.split_first()?;
    let size = match kind {
        0x00 | 0x01 => return Some((*kind, rest)),
        0x0a => 1,
        0x0b => 2,
        0x0c => 4,
        _ => return None,
    };
    let (bytes, rest) = rest.split_at_checked(size)?;
    bytes[1..]
        .iter()
        .all(|byte| *byte == 0)
        .then_some((bytes[0], rest))
}

pub fn self_test() -> bool {
    // From a PC with an Intel N150, from QEMU, and from inside a longer name.
    let intel = b"\x08_S5_\x12\x07\x04\x0a\x07\x00\x00\x00\x14";
    let qemu = b"\x10\x08_S5_\x12\x06\x04\x00\x00\x00\x00";
    let long = b"\x08\\_S5_\x12\x47\x01\x02\x0b\x05\x00\x01";
    let unrelated = b"\x5c_S5_\x12\x07\x04\x0a\x07\x00\x00\x00\x08_S5_";
    let mut fadt = [0u8; 276];
    fadt[64..68].copy_from_slice(&0x1804u32.to_le_bytes());
    fadt[113] = 1 << 2;
    fadt[116..124].copy_from_slice(&[1, 8, 0, 1, 0xf9, 0x0c, 0, 0]);
    fadt[128] = 6;
    let old = parse_ports(&fadt).control;
    fadt[172..180].copy_from_slice(&[1, 16, 0, 2, 0x04, 0x19, 0, 0]);
    find_off_state(intel) == Some([7, 0])
        && find_off_state(qemu) == Some([0, 0])
        && find_off_state(long) == Some([5, 1])
        && find_off_state(unrelated).is_none()
        && find_off_state(&intel[..9]).is_none()
        && old == [0x1804, 0]
        && parse_ports(&fadt).control == [0x1904, 0]
        && parse_reset(&fadt)
            == Some(Reset {
                port: PCI_RESET,
                value: 6,
            })
        && parse_reset(&fadt[..100]).is_none()
}

fn halt_forever() -> ! {
    crate::drivers::watchdog::stop();
    instructions::disable_interrupts();
    loop {
        instructions::halt();
    }
}
