//! Asks the servers in a process that has no rights, because their answers and those of name servers come
//! from strangers. The service is root, for the clock, and only takes a few numbers from it.

use std::{
    env,
    io::{self, Read},
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    process::{Command, ExitCode, Stdio},
};

use ristux_programs::{accounts::Account, describe};

use super::sntp::{self, Sample};

/// Whose rights it has: none.
const USER: &str = "timesync";
/// More than one line of an answer has.
const LONGEST: u64 = 1024;
const SECOND: i64 = 1_000_000_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub name: String,
    pub address: SocketAddr,
    pub sample: Sample,
}

pub fn account() -> Option<Account> {
    Account::by_name(USER)
}

/// Lets a process of this user ask one server after the other until one knows the time. `last` is the
/// one that was right before.
pub fn ask(account: &Account, servers: &[String], last: Option<&Answer>) -> Result<Answer, String> {
    let failed = |err: io::Error| describe(&err);
    let program = env::current_exe().map_err(failed)?;
    let mut command = Command::new(program);
    command.arg("--ask").env_clear().current_dir("/");
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    if let Some(last) = last.filter(|last| servers.contains(&last.name)) {
        command.arg(format!("{}={}", last.name, last.address.ip()));
    }
    command.args(servers);
    account.apply(&mut command);
    let mut child = command.spawn().map_err(failed)?;
    let mut text = Vec::new();
    let output = child.stdout.take().expect("it was asked for");
    let result = output.take(LONGEST).read_to_end(&mut text);
    // It has nothing more to say.
    let _ = child.kill();
    let _ = child.wait();
    result.map_err(failed)?;
    let text = String::from_utf8_lossy(&text);
    parse(&text, servers).unwrap_or_else(|| Err("the answer makes no sense".into()))
}

/// Reads what the process says, which may be in the hands of a stranger.
fn parse(text: &str, servers: &[String]) -> Option<Result<Answer, String>> {
    let line = text.strip_suffix('\n')?;
    if line.contains(char::is_control) && !line.starts_with("ok\t") {
        return None;
    }
    if let Some(problem) = line.strip_prefix("error ") {
        return Some(Err(problem.to_owned()));
    }
    let fields: Vec<&str> = line.split('\t').collect();
    let &["ok", name, address, offset, delay, error, stratum] = &fields[..] else {
        return None;
    };
    let name = servers.iter().find(|server| *server == name)?.clone();
    let address = SocketAddr::new(address.parse::<IpAddr>().ok()?, sntp::PORT);
    let sample = Sample {
        offset: offset.parse().ok().filter(|offset: &i64| offset.checked_abs().is_some())?,
        delay: delay.parse().ok().filter(|delay| (0..=60 * SECOND).contains(delay))?,
        error: error.parse().ok().filter(|error| (0..=60 * SECOND).contains(error))?,
        stratum: stratum.parse().ok().filter(|stratum| (1..=15).contains(stratum))?,
    };
    Some(Ok(Answer { name, address, sample }))
}

fn to_line(result: &Result<Answer, String>) -> String {
    match result {
        Ok(Answer { name, address, sample }) => format!(
            "ok\t{name}\t{}\t{}\t{}\t{}\t{}\n",
            address.ip(),
            sample.offset,
            sample.delay,
            sample.error,
            sample.stratum
        ),
        Err(problem) => format!("error {}\n", problem.replace(char::is_control, " ")),
    }
}

/// The process without rights. Its arguments are names, the first one with its address if that is known.
pub fn run(servers: &[&str]) -> ExitCode {
    print!("{}", to_line(&find(servers)));
    ExitCode::SUCCESS
}

fn find(servers: &[&str]) -> Result<Answer, String> {
    let mut problem = "there is no server".to_owned();
    for name in servers {
        let (name, found) = match name.split_once('=') {
            Some((name, address)) => {
                let address = address.parse::<IpAddr>().ok();
                (name, address.map(|address| SocketAddr::new(address, sntp::PORT)).into_iter().collect())
            }
            None => match (*name, sntp::PORT).to_socket_addrs() {
                Ok(found) => (*name, found.take(3).collect::<Vec<_>>()),
                Err(_) => {
                    problem = format!("{name} is not known");
                    continue;
                }
            },
        };
        for address in found {
            match sntp::ask(address) {
                Ok(sample) => {
                    let name = name.to_owned();
                    return Ok(Answer { name, address, sample });
                }
                Err(err) => problem = format!("{name} ({}): {err}", address.ip()),
            }
        }
    }
    Err(problem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let servers = ["a.example".to_owned(), "b.example".to_owned()];
        let answer = Answer {
            name: "b.example".into(),
            address: "[fe80::1]:123".parse().unwrap(),
            sample: Sample { offset: -5, delay: 7, error: 9, stratum: 2 },
        };
        let line = to_line(&Ok(answer.clone()));
        assert_eq!(parse(&line, &servers), Some(Ok(answer)));
        let line = to_line(&Err("a.example\nis not known".into()));
        assert_eq!(parse(&line, &servers), Some(Err("a.example is not known".into())));
    }

    #[test]
    fn nonsense() {
        let servers = ["a".to_owned()];
        let right = "ok\ta\t10.0.0.1\t1\t2\t3\t4\n";
        assert!(parse(right, &servers).is_some_and(|result| result.is_ok()));
        for wrong in [
            "",
            "ok",
            "ok\ta\t10.0.0.1\t1\t2\t3\t4",
            "ok\tb\t10.0.0.1\t1\t2\t3\t4\n",
            "ok\ta\tserver\t1\t2\t3\t4\n",
            "ok\ta\t10.0.0.1\t-9223372036854775808\t2\t3\t4\n",
            "ok\ta\t10.0.0.1\t1\t-2\t3\t4\n",
            "ok\ta\t10.0.0.1\t1\t2\t9223372036854775807\t4\n",
            "ok\ta\t10.0.0.1\t1\t2\t3\t16\n",
            "ok\ta\t10.0.0.1\t1\t2\t3\t4\t5\n",
            "error \u{1b}[2J\n",
            "error a\nerror b\n",
        ] {
            assert_eq!(parse(wrong, &servers), None, "{wrong:?}");
        }
    }
}
