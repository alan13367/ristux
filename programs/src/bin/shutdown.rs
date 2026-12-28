//! `shutdown`, also as `poweroff`, `reboot`, and `halt`.

use std::{env, process::ExitCode, thread, time::Duration};

use ristux_programs::{args, dates};

const HELP: &str = "\
usage: shutdown [OPTIONS] [now|+MINUTES|HH:MM]
options: -r/--reboot -h/--halt -p/--poweroff -t/--delay SECONDS -k/--dry-run
         -f/--force, without ending the programs first
";

#[derive(Clone, Copy)]
enum Action {
    PowerOff,
    Restart,
    Halt,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::PowerOff => "poweroff",
            Self::Restart => "reboot",
            Self::Halt => "halt",
        }
    }

    /// The first program ends the others before it calls the kernel.
    fn start(self, is_forced: bool) -> bool {
        let signal = match self {
            Self::PowerOff => libc::SIGUSR2,
            Self::Restart => libc::SIGTERM,
            Self::Halt => libc::SIGUSR1,
        };
        match is_forced {
            true => self.force(),
            // SAFETY: This uses no memory of this program.
            false => unsafe { libc::kill(1, signal) >= 0 },
        }
    }

    #[cfg(target_os = "ristux")]
    fn force(self) -> bool {
        let how = match self {
            Self::PowerOff => libc::RB_POWER_OFF,
            Self::Restart => libc::RB_AUTOBOOT,
            Self::Halt => libc::RB_HALT_SYSTEM,
        };
        // SAFETY: This uses no memory of this program.
        unsafe { libc::reboot(how) >= 0 }
    }

    /// Only for the tests, which also run elsewhere.
    #[cfg(not(target_os = "ristux"))]
    fn force(self) -> bool {
        false
    }
}

struct Plan {
    action: Action,
    delay: Option<u64>,
    is_trial: bool,
    is_forced: bool,
}

/// Seconds until the clock shows this time, in the time zone of the system.
fn until(text: &str, now: i64) -> Option<u64> {
    let (hour, minute) = text.split_once(':')?;
    let number = |text: &str, limit: i32| {
        let is_fine = text.bytes().all(|byte| byte.is_ascii_digit());
        text.parse().ok().filter(|it| is_fine && *it < limit)
    };
    let (hour, minute) = (number(hour, 24)?, number(minute, 60)?);
    // Days can have 23 or 25 hours, so tomorrow is another day and not a number of seconds.
    let at = |days: i32| {
        let mut parts = dates::parts(now, false);
        parts.tm_mday += days;
        (parts.tm_hour, parts.tm_min, parts.tm_sec) = (hour, minute, 0);
        parts.tm_isdst = -1;
        dates::time(&mut parts, false)
    };
    let time = Some(at(0))
        .filter(|time| *time > now)
        .unwrap_or_else(|| at(1));
    u64::try_from(time - now).ok()
}

fn read(name: &str, args: &[String], now: i64) -> Result<Plan, String> {
    let mut plan = Plan {
        action: match name {
            "reboot" => Action::Restart,
            "halt" => Action::Halt,
            _ => Action::PowerOff,
        },
        delay: None,
        is_trial: false,
        is_forced: false,
    };
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let seconds = |text: &str| {
            let seconds: Result<u64, _> = text.parse();
            seconds.map_err(|_| "shutdown: invalid delay seconds\n".to_owned())
        };
        let delay = match arg {
            "-r" | "--reboot" | "reboot" => {
                plan.action = Action::Restart;
                continue;
            }
            "-h" | "--halt" | "halt" => {
                plan.action = Action::Halt;
                continue;
            }
            "-p" | "-P" | "--poweroff" | "poweroff" => {
                plan.action = Action::PowerOff;
                continue;
            }
            "-k" | "--dry-run" => {
                plan.is_trial = true;
                continue;
            }
            "-f" | "--force" => {
                plan.is_forced = true;
                continue;
            }
            "now" => 0,
            "-t" | "--delay" => seconds(args.next().ok_or("shutdown: missing delay seconds\n")?)?,
            _ => {
                if let Some(text) = arg.strip_prefix("--delay=") {
                    seconds(text)?
                } else if let Some(text) = arg.strip_prefix('+') {
                    let minutes: Result<u64, _> = text.parse();
                    let minutes = minutes.map_err(|_| "shutdown: invalid +MINUTES time\n")?;
                    minutes
                        .checked_mul(60)
                        .ok_or("shutdown: delay too large\n")?
                } else if arg.contains(':') {
                    until(arg, now).ok_or("shutdown: invalid HH:MM time\n")?
                } else {
                    return Err(HELP.into());
                }
            }
        };
        if plan.delay.replace(delay).is_some() {
            return Err("shutdown: multiple time arguments\n".into());
        }
    }
    Ok(plan)
}

fn in_words(seconds: u64) -> String {
    format!("{seconds} second{}", if seconds == 1 { "" } else { "s" })
}

fn wait(mut left: u64) {
    while left > 0 {
        if left <= 10 || left % 60 == 0 {
            println!("shutdown: {} remaining", in_words(left));
        }
        // Then the rest is whole minutes, and at the end single seconds.
        let step = match left {
            ..=10 => 1,
            11..=60 => left - 10,
            _ => (left - 1) % 60 + 1,
        };
        thread::sleep(Duration::from_secs(step));
        left -= step;
    }
}

fn main() -> ExitCode {
    let name = env::args_os().next().unwrap_or_default();
    let name = name.to_string_lossy();
    let name = name.rsplit('/').next().unwrap_or_default();
    let args: Vec<String> = args::all()
        .iter()
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    if args.iter().any(|arg| arg == "--help") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let plan = match read(name, &args, dates::now()) {
        Ok(plan) => plan,
        Err(message) => {
            eprint!("{message}");
            return ExitCode::from(2);
        }
    };
    if let Some(delay) = plan.delay.filter(|delay| *delay > 0) {
        let (action, delay_text) = (plan.action.name(), in_words(delay));
        println!("shutdown: scheduled {action} in {delay_text}");
        wait(delay);
    }
    if plan.is_trial {
        println!("shutdown: dry run complete; kernel reboot syscall skipped");
        return ExitCode::SUCCESS;
    }
    println!(
        "{}",
        match plan.action {
            Action::PowerOff => "powering off",
            Action::Restart => "rebooting",
            Action::Halt => "halting",
        }
    );
    if !plan.action.start(plan.is_forced) {
        eprintln!("shutdown: only root may do this");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_local() {
        // Some moment, in whatever time zone this computer has.
        let now = 1_767_323_045;
        let parts = dates::parts(now, false);
        let shown = |minutes: i32| {
            let minutes = (parts.tm_hour * 60 + parts.tm_min + minutes).rem_euclid(24 * 60);
            format!("{:02}:{:02}", minutes / 60, minutes % 60)
        };
        let second = parts.tm_sec as u64;
        assert_eq!(until(&shown(1), now), Some(60 - second));
        // This minute has begun already, so it means tomorrow.
        assert_eq!(until(&shown(0), now), Some(24 * 3600 - second));
        for wrong in ["", ":", "24:00", "12:60", "+1:00", "12", "1:2:3"] {
            assert_eq!(until(wrong, now), None, "{wrong}");
        }
    }

    #[test]
    fn delays_are_read() {
        let delay = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|it| (*it).to_owned()).collect();
            read("shutdown", &args, 0).map(|plan| plan.delay)
        };
        assert_eq!(delay(&["-r", "now"]), Ok(Some(0)));
        assert_eq!(delay(&["+2"]), Ok(Some(120)));
        assert_eq!(delay(&["-t", "5"]), Ok(Some(5)));
        assert_eq!(delay(&[]), Ok(None));
        assert!(delay(&["+1", "now"]).is_err());
        assert!(delay(&["+307445734561825861"]).is_err());
        assert!(delay(&["later"]).is_err());
    }
}
