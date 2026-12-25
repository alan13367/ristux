//! `scp` copies files between computers.

use std::{
    env, fs, io,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use ristux_programs::{args::Known, describe};
use ristux_ssh::{
    old_copy::{Copy, Settings},
    sftp::{Client, join, last_part},
    transfer::Copier,
};

const KNOWN: Known = Known {
    short: "346ABCc:D:dF:fi:J:l:Oo:P:pqRrS:sTtvX:",
    long: &[],
    stops_early: false,
};

const USAGE: &str = "\
usage: scp [-346ABCOpqRrsTv] [-c cipher] [-D sftp_server_path] [-F ssh_config]
           [-i identity_file] [-J destination] [-l limit] [-o ssh_option]
           [-P port] [-S program] [-X sftp_option] source ... target";

/// A path, here or at another computer.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Place {
    /// As `ssh` wants it, and a port.
    host: Option<(String, Option<String>)>,
    path: String,
}

impl Place {
    fn parse(text: &str) -> Self {
        if let Some(rest) = text.strip_prefix("scp://") {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            let has_port = host
                .rsplit_once(':')
                .filter(|(_, port)| port.parse::<u16>().is_ok());
            let (host, port) =
                has_port.map_or((host, None), |(host, port)| (host, Some(port.to_owned())));
            let host = Some((host.to_owned(), port));
            return Self {
                host,
                path: path.to_owned(),
            };
        }
        // A colon after a slash belongs to the name of a file here.
        let bracket = text
            .find("]:")
            .filter(|_| text.contains('['))
            .map(|at| at + 1);
        let colon = bracket.or_else(|| text.find(':'));
        match colon.filter(|at| *at > 0 && !text[..*at].contains('/')) {
            Some(at) => Self {
                host: Some((text[..at].to_owned(), None)),
                path: text[at + 1..].to_owned(),
            },
            None => Self {
                host: None,
                path: text.to_owned(),
            },
        }
    }
}

struct Program {
    program: String,
    args: Vec<String>,
}

impl Program {
    fn connect(&self, (host, port): &(String, Option<String>)) -> Result<Client, String> {
        let mut command = Command::new(&self.program);
        command.args([
            "-x",
            "-oPermitLocalCommand=no",
            "-oClearAllForwardings=yes",
            "-oRemoteCommand=none",
            "-oRequestTTY=no",
        ]);
        command.args(&self.args);
        command.args(port.iter().flat_map(|port| ["-p", port]));
        command.args(["-s", "--", host, "sftp"]);
        Client::start(command).map_err(|err| match err.kind() {
            // `ssh` has said why.
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => {
                "Connection closed".to_owned()
            }
            _ => describe(&err),
        })
    }
}

/// The path that a server knows, for one that somebody has typed.
fn remote_path(path: &str) -> &str {
    match path.strip_prefix("~/").unwrap_or(path) {
        "" | "~" => ".",
        path => path,
    }
}

fn run(args: Vec<Vec<u8>>) -> Result<bool, String> {
    let found = KNOWN.parse(args).map_err(|err| format!("{err}\n{USAGE}"))?;
    let text =
        |bytes: Vec<u8>| String::from_utf8(bytes).map_err(|_| "a name is not UTF-8".to_owned());
    let mut copier = Copier::new("scp");
    let mut ssh = Program {
        program: "ssh".into(),
        args: Vec::new(),
    };
    // What older clients start here
    let (mut end, mut wants_directory) = (None, false);
    for (letter, value) in found.options {
        let value = value.map(text).transpose()?.unwrap_or_default();
        match letter {
            'r' => copier.is_recursive = true,
            'p' => copier.keeps = true,
            'q' => {
                copier.shows = false;
                ssh.args.push("-q".into());
            }
            'P' => ssh.args.extend(["-p".into(), value]),
            'B' => ssh.args.push("-oBatchMode=yes".into()),
            'S' => ssh.program = value,
            'F' | 'i' | 'J' | 'o' | 'c' => ssh.args.extend([format!("-{letter}"), value]),
            'v' => ssh.args.push("-v".into()),
            't' | 'f' => end = Some(letter),
            'd' => wants_directory = true,
            'O' => {
                return Err(
                    "the old protocol (-O) is only supported for clients of this computer".into(),
                );
            }
            _ => {}
        }
    }
    if let Some(end) = end {
        let settings = Settings {
            is_recursive: copier.is_recursive,
            keeps: copier.keeps,
            wants_directory,
        };
        let copy = Copy::new(io::stdin().lock(), io::stdout().lock(), settings);
        let paths: Vec<PathBuf> = found
            .rest
            .iter()
            .map(|path| ristux_programs::path(path))
            .collect();
        let result = match (end, &paths[..]) {
            ('t', [path]) => copy.take(path),
            ('f', [_, ..]) => copy.give(&paths),
            _ => return Err("ambiguous target".into()),
        };
        return result.map_err(|err| describe(&err));
    }
    let mut places = Vec::new();
    for arg in found.rest {
        places.push(Place::parse(&text(arg)?));
    }
    let Some(target) = places.pop().filter(|_| !places.is_empty()) else {
        return Err(USAGE.into());
    };
    let mut there = match &target.host {
        Some(host) => Some(ssh.connect(host)?),
        None => None,
    };
    let lost = |err: io::Error| match err.kind() {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => "Connection closed".to_owned(),
        _ => describe(&err),
    };
    let to = if target.host.is_some() {
        remote_path(&target.path)
    } else {
        &target.path
    };
    let is_directory = match &mut there {
        Some(sftp) => sftp.stat(to, true).is_ok_and(|info| info.is_directory()),
        None => Path::new(to).is_dir(),
    };
    if !is_directory && (places.len() > 1 || to.ends_with('/')) {
        let why = if to.ends_with('/') && places.len() == 1 {
            "No such file or directory"
        } else {
            "Not a directory"
        };
        return Err(format!("{to}: {why}"));
    }
    let mut from: Option<((String, Option<String>), Client)> = None;
    for place in places {
        let Some(host) = &place.host else {
            let path = PathBuf::from(&place.path);
            let name = fs::canonicalize(&path)
                .ok()
                .and_then(|path| Some(path.file_name()?.to_owned()));
            let name = path
                .file_name()
                .map(ToOwned::to_owned)
                .or(name)
                .unwrap_or_default();
            let goal = if is_directory {
                join(to, &name.to_string_lossy())
            } else {
                to.to_owned()
            };
            match &mut there {
                Some(sftp) => copier.put(sftp, &path, &goal).map_err(lost)?,
                None => {
                    let letters = if copier.keeps { "-Rp" } else { "-R" };
                    let mut command = Command::new("cp");
                    if copier.is_recursive || copier.keeps {
                        command.arg(if copier.is_recursive { letters } else { "-p" });
                    }
                    let status = command.arg("--").arg(&path).arg(to).status();
                    copier.has_failed |= !status.is_ok_and(|status| status.success());
                }
            }
            continue;
        };
        if from.as_ref().is_none_or(|(own, _)| own != host) {
            if let Some((_, old)) = from.take() {
                old.end();
            }
            from = Some((host.clone(), ssh.connect(host)?));
        }
        let Some((_, sftp)) = &mut from else { continue };
        let paths = match sftp.find(remote_path(&place.path)) {
            Ok(paths) => paths,
            Err(err) => {
                copier.complain(&place.path, &err);
                continue;
            }
        };
        if paths.len() > 1 && !is_directory {
            return Err(format!("{to}: Not a directory"));
        }
        for path in paths {
            let mut name = last_part(&path).to_owned();
            if ["", ".", ".."].contains(&&*name) {
                let real = sftp.real_path(&path).map_err(lost)?;
                name = last_part(&real).to_owned();
            }
            let Some(there) = &mut there else {
                let goal = if is_directory {
                    Path::new(to).join(&name)
                } else {
                    to.into()
                };
                copier.get(sftp, &path, &goal).map_err(lost)?;
                continue;
            };
            // From one computer to another one, by way of this one
            let place = env::temp_dir().join(format!("scp-{}", std::process::id()));
            let mut builder = fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(&place).map_err(|err| describe(&err))?;
            let middle = place.join(if name.is_empty() { "root" } else { &name });
            let goal = if is_directory {
                join(to, &name)
            } else {
                to.to_owned()
            };
            let failed = std::mem::replace(&mut copier.has_failed, false);
            let mut result = copier.get(sftp, &path, &middle);
            if result.is_ok() && middle.exists() {
                result = copier.put(there, &middle, &goal);
            }
            copier.has_failed |= failed;
            let _ = fs::remove_dir_all(&place);
            result.map_err(lost)?;
        }
    }
    for sftp in there.into_iter().chain(from.map(|(_, sftp)| sftp)) {
        copier.has_failed |= sftp.end() != 0;
    }
    Ok(!copier.has_failed)
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1).map(OsStringExt::into_vec).collect()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!(
                "{}{err}",
                if err.starts_with("usage") {
                    ""
                } else {
                    "scp: "
                }
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        let host = |host: &str, port: Option<&str>, path: &str| Place {
            host: Some((host.into(), port.map(Into::into))),
            path: path.into(),
        };
        let here = |path: &str| Place {
            host: None,
            path: path.into(),
        };
        assert_eq!(Place::parse("me@a:b/c"), host("me@a", None, "b/c"));
        assert_eq!(Place::parse("a:"), host("a", None, ""));
        assert_eq!(Place::parse("[::1]:x"), host("[::1]", None, "x"));
        assert_eq!(
            Place::parse("scp://me@a:22//etc/x"),
            host("me@a", Some("22"), "/etc/x")
        );
        assert_eq!(Place::parse("./a:b"), here("./a:b"));
        assert_eq!(Place::parse(":b"), here(":b"));
        assert_eq!(Place::parse("b"), here("b"));
    }
}
