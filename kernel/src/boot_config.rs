use crate::sync::spinlock::SpinLock;

static CMDLINE: SpinLock<Option<&'static str>> = SpinLock::new(None);

pub fn init(cmdline: Option<&'static str>) {
    *CMDLINE.lock() = cmdline;
}

pub fn command_line() -> Option<&'static str> {
    *CMDLINE.lock()
}

pub fn contains(flag: &str) -> bool {
    command_line()
        .map(|cmdline| cmdline.split_whitespace().any(|part| part == flag))
        .unwrap_or(false)
}

pub fn value(name: &str) -> Option<&'static str> {
    find(command_line()?, name)
}

/// For an error of the kernel, which may have happened while this was locked.
pub fn value_without_lock(name: &str) -> Option<&'static str> {
    find((*CMDLINE.try_lock()?)?, name)
}

fn find(line: &'static str, name: &str) -> Option<&'static str> {
    line.split_whitespace().find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key == name).then_some(value)
    })
}
