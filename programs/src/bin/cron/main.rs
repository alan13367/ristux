//! `cron` runs commands at the times that tables name, and `crontab` changes the table of a user.
//! See `docs/services.md`.

mod service;
mod table;
mod user;

use std::{env, process::ExitCode};

/// Where the tables of the users are. Only root can look into it.
const TABLES: &str = "/var/spool/cron/crontabs";
/// Where `crontab` reaches the service, which has the rights to write there.
const SOCKET: &str = "/run/cron.sock";

const HELP: &str = "\
Usage: cron [-f]
Run the commands of /etc/crontab, /etc/cron.d, and the tables of the users. The system starts this:
'systemctl status cron' shows it, and 'crontab -e' changes your table.
";

fn main() -> ExitCode {
    let name = env::args().next().unwrap_or_default();
    if name.rsplit('/').next() == Some("crontab") {
        return user::main();
    }
    if env::args().skip(1).any(|word| word != "-f") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match service::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("cron: {why}");
            ExitCode::FAILURE
        }
    }
}
