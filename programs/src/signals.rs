//! The names of signals.

pub const NAMES: [&str; 31] = [
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
    "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
    "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "POLL", "PWR", "SYS",
];

/// The number that a name, with or without `SIG`, or a number stands for.
pub fn number(name: &str) -> Option<i32> {
    if let Ok(number) = name.parse() {
        return (0..=64).contains(&number).then_some(number);
    }
    let name = name.to_uppercase();
    let name = match name.strip_prefix("SIG").unwrap_or(&name) {
        "IO" => "POLL",
        "CLD" => "CHLD",
        "IOT" => "ABRT",
        name => name,
    };
    let found = NAMES.iter().position(|known| *known == name);
    found.map(|index| index as i32 + 1)
}
