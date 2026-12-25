//! `sftp` looks at the files of another computer, and copies them, with commands.

use std::{
    env,
    fs::File,
    io::{self, BufRead, BufReader, IsTerminal, Write},
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use ristux_programs::{args::Known, describe, terminal};
use ristux_ssh::{
    sftp::{Attributes, Client, join, last_part},
    transfer::{Copier, harmless},
};

const KNOWN: Known = Known {
    short: "46AaB:b:Cc:D:F:fi:J:l:No:P:pqR:rS:s:vX:",
    long: &[],
    stops_early: false,
};

const USAGE: &str = "\
usage: sftp [-46AaCfNpqrv] [-b batchfile] [-F ssh_config] [-i identity_file]
          [-J destination] [-o ssh_option] [-P port] [-S program] destination";

const HELP: &str = "\
Available commands:
bye | exit | quit                  Quit sftp
cd path                            Change remote directory to 'path'
chmod mode path                    Change permissions of file 'path' to 'mode'
chown own path                     Change owner of file 'path' to 'own'
chgrp grp path                     Change group of file 'path' to 'grp'
get [-pR] remote [local]           Download file
help | ?                           Display this help text
lcd path                           Change local directory to 'path'
lls [ls-options [path]]            Display local directory listing
lmkdir path                        Create local directory
ln [-s] oldpath newpath            Link remote file
lpwd                               Print local working directory
ls [-1al] [path]                   Display remote directory listing
mkdir path                         Create remote directory
put [-pR] local [remote]           Upload file
pwd                                Display remote working directory
rename oldpath newpath             Rename remote file
rm path                            Delete remote file
rmdir path                         Remove remote directory
!command                           Execute 'command' in local shell";

/// The words of a line, in which quotes and backslashes protect spaces.
fn words(line: &str) -> Result<Vec<String>, String> {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None);
    let mut letters = line.chars();
    while let Some(letter) = letters.next() {
        match (quote, letter) {
            (Some(own), _) if own == letter => quote = None,
            (None, '\'' | '"') => {
                quote = Some(letter);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => {
                let next = letters.next().ok_or("a backslash is at the end")?;
                word.get_or_insert_default().push(next);
            }
            (None, letter) if letter.is_whitespace() => words.extend(word.take()),
            (None, '#') if word.is_none() => break,
            _ => word.get_or_insert_default().push(letter),
        }
    }
    if quote.is_some() {
        return Err("Unterminated quoted argument".into());
    }
    words.extend(word);
    Ok(words)
}

struct Session {
    sftp: Client,
    copier: Copier,
    /// The directory over there.
    place: String,
}

enum Failure {
    /// Said to the user; the connection is still there.
    Command(String),
    Lost,
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::InvalidData => Self::Lost,
            _ => Self::Command(describe(&err)),
        }
    }
}

/// Says which file an error is about.
fn about(name: &str) -> impl Fn(io::Error) -> Failure {
    move |err| match Failure::from(err) {
        Failure::Command(why) => Failure::Command(format!("{}: {why}", harmless(name))),
        lost => lost,
    }
}

impl Session {
    fn path(&self, name: &str) -> String {
        join(&self.place, name)
    }

    fn list(&mut self, args: &[String], options: &str) -> Result<(), Failure> {
        let mut entries = Vec::new();
        let wanted = args.first().cloned();
        let path = self.path(wanted.as_deref().unwrap_or(""));
        let paths = self.sftp.find(&path).map_err(about(&path))?;
        let is_one = paths.len() == 1;
        for path in paths {
            let info = self.sftp.stat(&path, true).map_err(about(&path))?;
            if info.is_directory() && is_one {
                entries.extend(self.sftp.list(&path).map_err(about(&path))?);
                continue;
            }
            // The server tells the long line only with the directory.
            let (directory, name) = path.rsplit_once('/').unwrap_or((".", &path));
            let directory = if directory.is_empty() { "/" } else { directory };
            let all = self.sftp.list(directory).map_err(about(&path))?;
            entries.extend(all.into_iter().find(|entry| entry.name == name));
        }
        if !options.contains('a')
            && wanted.is_none_or(|wanted| !last_part(&wanted).starts_with('.'))
        {
            entries.retain(|entry| !entry.name.starts_with('.'));
        }
        if options.contains('l') {
            entries
                .iter()
                .for_each(|entry| println!("{}", harmless(&entry.line)));
            return Ok(());
        }
        let names: Vec<_> = entries.iter().map(|entry| harmless(&entry.name)).collect();
        let widest = names
            .iter()
            .map(|name| name.chars().count())
            .max()
            .unwrap_or(0)
            + 2;
        let columns = if options.contains('1') || !io::stdout().is_terminal() {
            1
        } else {
            (terminal::width() / widest).max(1)
        };
        let rows = names.len().div_ceil(columns);
        for row in 0..rows {
            let line: String = names
                .iter()
                .skip(row)
                .step_by(rows)
                .map(|name| format!("{name:<widest$}"))
                .collect();
            println!("{}", line.trim_end());
        }
        Ok(())
    }

    fn get(&mut self, args: &[String]) -> Result<(), Failure> {
        let [from, to @ ..] = args else {
            return Err(Failure::Command(
                "You must specify at least one path after a get command.".into(),
            ));
        };
        let from = self.path(from);
        let paths = self.sftp.find(&from).map_err(about(&from))?;
        let to = to.first().map(PathBuf::from);
        for path in &paths {
            let name = last_part(path);
            let goal = match &to {
                Some(to) if to.is_dir() || paths.len() > 1 => to.join(name),
                Some(to) => to.clone(),
                None => name.into(),
            };
            println!("Fetching {} to {}", harmless(path), goal.display());
            self.copier
                .get(&mut self.sftp, path, &goal)
                .map_err(|_| Failure::Lost)?;
        }
        Ok(())
    }

    fn put(&mut self, args: &[String]) -> Result<(), Failure> {
        let [from, to @ ..] = args else {
            return Err(Failure::Command(
                "You must specify at least one path after a put command.".into(),
            ));
        };
        let to = self.path(to.first().map_or("", |to| to));
        let is_directory = self
            .sftp
            .stat(&to, true)
            .is_ok_and(|info| info.is_directory());
        let paths = local_files(from);
        for path in &paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let goal = if is_directory {
                join(&to, &name)
            } else {
                to.clone()
            };
            println!("Uploading {} to {}", path.display(), harmless(&goal));
            self.copier
                .put(&mut self.sftp, path, &goal)
                .map_err(|_| Failure::Lost)?;
        }
        Ok(())
    }

    /// Does one command. Gives whether there will be more.
    fn run(&mut self, line: &str) -> Result<bool, Failure> {
        let line = line.trim();
        if let Some(command) = line.strip_prefix('!') {
            let shell = env::var("SHELL").unwrap_or_else(|_| "sh".into());
            let mut program = Command::new(shell);
            if !command.trim().is_empty() {
                program.args(["-c", command]);
            }
            program.status()?;
            return Ok(true);
        }
        let mut words = words(line).map_err(Failure::Command)?;
        if words.is_empty() {
            return Ok(true);
        }
        let command = words.remove(0).to_lowercase();
        let mut options = String::new();
        if command != "lls" {
            while words
                .first()
                .is_some_and(|word| word.len() > 1 && word.starts_with('-'))
            {
                options += &words.remove(0)[1..];
            }
        }
        let missing = |count: usize| {
            let text = format!(
                "You must specify {} after a {command} command.",
                if count == 1 { "a path" } else { "two paths" }
            );
            Err(Failure::Command(text))
        };
        match (command.as_str(), &words[..]) {
            ("bye" | "exit" | "quit", _) => return Ok(false),
            ("help" | "?", _) => println!("{HELP}"),
            ("pwd", _) => println!("Remote working directory: {}", harmless(&self.place)),
            ("lpwd", _) => println!("Local working directory: {}", env::current_dir()?.display()),
            ("cd", args) => {
                let path = args
                    .first()
                    .map_or_else(|| ".".to_owned(), |path| self.path(path));
                let path = self.sftp.real_path(&path).map_err(about(&path))?;
                if !self
                    .sftp
                    .stat(&path, true)
                    .map_err(about(&path))?
                    .is_directory()
                {
                    return Err(Failure::Command(format!(
                        "Can't change directory: \"{}\" is not a directory",
                        harmless(&path)
                    )));
                }
                self.place = path;
            }
            ("lcd", args) => {
                let home = env::var("HOME").unwrap_or_default();
                let path = args.first().unwrap_or(&home);
                env::set_current_dir(path).map_err(about(path))?;
            }
            ("ls" | "dir", args) => self.list(args, &options)?,
            ("lls", args) => drop(Command::new("ls").args(args).status()?),
            ("lmkdir", [path]) => std::fs::create_dir(path).map_err(about(path))?,
            ("get" | "reget" | "mget" | "put" | "reput" | "mput", args) => {
                let old = (self.copier.is_recursive, self.copier.keeps);
                self.copier.is_recursive |= options.contains(['r', 'R']);
                self.copier.keeps |= options.contains(['p', 'P']);
                let result = if command.contains("get") {
                    self.get(args)
                } else {
                    self.put(args)
                };
                (self.copier.is_recursive, self.copier.keeps) = old;
                result?;
                if std::mem::take(&mut self.copier.has_failed) {
                    // It was said already.
                    return Err(Failure::Command(String::new()));
                }
            }
            ("mkdir", [path]) => self
                .sftp
                .make_directory(&self.path(path), 0o777)
                .map_err(about(path))?,
            ("rmdir", [path]) => self
                .sftp
                .remove_directory(&self.path(path))
                .map_err(about(path))?,
            ("rm" | "delete", [path]) => {
                for path in self.sftp.find(&self.path(path)).map_err(about(path))? {
                    println!("Removing {}", harmless(&path));
                    self.sftp.remove(&path).map_err(about(&path))?;
                }
            }
            ("rename", [from, to]) => {
                let (from, to) = (self.path(from), self.path(to));
                self.sftp.rename(&from, &to).map_err(about(&from))?;
            }
            ("ln" | "symlink", [from, to]) => {
                if command == "ln" && !options.contains('s') {
                    return Err(Failure::Command(
                        "only 'ln -s' is supported on Ristux".into(),
                    ));
                }
                self.sftp.link(from, &self.path(to)).map_err(about(to))?;
            }
            ("chmod", [mode, path]) => {
                let mode = u32::from_str_radix(mode, 8);
                let mode = mode.map_err(|_| {
                    Failure::Command(
                        "You must supply a numeric argument to the chmod command.".into(),
                    )
                })?;
                let change = Attributes {
                    mode: Some(mode),
                    ..Attributes::default()
                };
                self.sftp
                    .change(&self.path(path), &change)
                    .map_err(about(path))?;
            }
            ("chown" | "chgrp", [own, path]) => {
                let own = own.parse();
                let own = own.map_err(|_| {
                    Failure::Command(format!(
                        "You must supply a numeric argument to the {command} command."
                    ))
                })?;
                let path = self.path(path);
                let old = self
                    .sftp
                    .stat(&path, true)
                    .map_err(about(&path))?
                    .owner
                    .unwrap_or((own, own));
                let owner = Some(if command == "chown" {
                    (own, old.1)
                } else {
                    (old.0, own)
                });
                self.sftp
                    .change(
                        &path,
                        &Attributes {
                            owner,
                            ..Attributes::default()
                        },
                    )
                    .map_err(about(&path))?;
            }
            ("rename" | "ln" | "symlink" | "chmod" | "chown" | "chgrp", _) => return missing(2),
            ("mkdir" | "rmdir" | "rm" | "lmkdir", _) => return missing(1),
            _ => return Err(Failure::Command("Invalid command.".into())),
        }
        Ok(true)
    }
}

/// Files here that a pattern stands for. Only the last part can have one.
fn local_files(pattern: &str) -> Vec<PathBuf> {
    let path = PathBuf::from(pattern);
    let Some(name) = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return vec![path];
    };
    if !name.contains(['*', '?']) || path.exists() {
        return vec![path];
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let entries = std::fs::read_dir(parent.unwrap_or(Path::new(".")))
        .into_iter()
        .flatten()
        .flatten();
    let fits = entries
        .filter(|entry| ristux_ssh::config::fits(&name, &entry.file_name().to_string_lossy()));
    let mut found: Vec<_> = fits
        .map(|entry| parent.map_or_else(|| entry.file_name().into(), |_| entry.path()))
        .collect();
    found.sort();
    if found.is_empty() { vec![path] } else { found }
}

fn run(args: Vec<Vec<u8>>) -> Result<bool, String> {
    let found = KNOWN.parse(args).map_err(|err| format!("{err}\n{USAGE}"))?;
    let text =
        |bytes: Vec<u8>| String::from_utf8(bytes).map_err(|_| "a name is not UTF-8".to_owned());
    let mut copier = Copier::new("sftp");
    let (mut program, mut options, mut batch) = ("ssh".to_owned(), Vec::new(), None);
    for (letter, value) in found.options {
        let value = value.map(text).transpose()?.unwrap_or_default();
        match letter {
            'r' => copier.is_recursive = true,
            'p' => copier.keeps = true,
            'q' => copier.shows = false,
            'b' => {
                options.push("-oBatchMode=yes".into());
                batch = Some(value);
            }
            'P' => options.extend(["-p".into(), value]),
            'S' => program = value,
            'F' | 'i' | 'J' | 'o' | 'c' => options.extend([format!("-{letter}"), value]),
            'v' => options.push("-v".into()),
            _ => {}
        }
    }
    let mut rest = found.rest.into_iter();
    let Some(destination) = rest.next().map(text).transpose()? else {
        return Err(USAGE.into());
    };
    let mut port = None;
    let (host, path) = match destination.strip_prefix("sftp://") {
        Some(rest) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            match host
                .rsplit_once(':')
                .filter(|(_, own)| own.parse::<u16>().is_ok())
            {
                Some((host, own)) => {
                    port = Some(own.to_owned());
                    (host.to_owned(), path.to_owned())
                }
                None => (host.to_owned(), path.to_owned()),
            }
        }
        None => {
            let start = destination.find("]:").map_or(0, |at| at + 1);
            let colon = destination[start..]
                .find(':')
                .map(|at| start + at)
                .filter(|_| !destination.starts_with('[') || start > 0);
            match colon {
                Some(at) => (
                    destination[..at].to_owned(),
                    destination[at + 1..].to_owned(),
                ),
                None => (destination, String::new()),
            }
        }
    };
    let input: Option<Box<dyn BufRead>> = match batch.as_deref() {
        None => None,
        Some("-") => Some(Box::new(io::stdin().lock())),
        Some(path) => {
            let file = File::open(path).map_err(|err| format!("{} ({path}).", describe(&err)))?;
            Some(Box::new(BufReader::new(file)))
        }
    };
    let is_batch = input.is_some();
    copier.shows &= !is_batch;
    let mut input = input.unwrap_or_else(|| Box::new(io::stdin().lock()));
    let mut ssh = Command::new(program);
    ssh.args([
        "-x",
        "-oPermitLocalCommand=no",
        "-oClearAllForwardings=yes",
        "-oRemoteCommand=none",
        "-oRequestTTY=no",
    ]);
    ssh.args(options)
        .args(port.iter().flat_map(|port| ["-p", port]))
        .args(["-s", "--", &host, "sftp"]);
    let closed = |_| "Connection closed".to_owned();
    let mut sftp = Client::start(ssh).map_err(closed)?;
    let place = sftp.real_path(".").map_err(closed)?;
    let mut session = Session {
        sftp,
        copier,
        place,
    };
    if !is_batch {
        eprintln!("Connected to {host}.");
    }
    if !path.is_empty() {
        let full = session.path(&path);
        let is_directory = session
            .sftp
            .stat(&full, true)
            .is_ok_and(|info| info.is_directory());
        if !is_directory {
            // It only gets this one file.
            let mut args = vec![path];
            args.extend(rest.next().map(text).transpose()?);
            let result = session.get(&args);
            if let Err(Failure::Command(why)) = &result {
                eprintln!("{why}");
            }
            let is_done = result.is_ok() && !session.copier.has_failed;
            return Ok(session.sftp.end() == 0 && is_done);
        }
        session.place = session.sftp.real_path(&full).map_err(closed)?;
    }
    let is_talk = !is_batch && io::stdin().is_terminal();
    let mut has_failed = false;
    loop {
        if is_talk {
            print!("sftp> ");
            let _ = io::stdout().flush();
        }
        let mut line = String::new();
        if input.read_line(&mut line).map_err(|err| describe(&err))? == 0 {
            if is_talk {
                println!();
            }
            break;
        }
        if !is_talk {
            print!("sftp> {}{}", line.trim_end(), "\n");
        }
        // As in other programs, a hyphen lets it go on after an error.
        let (line, may_fail) = line
            .strip_prefix('-')
            .map_or((&*line, false), |line| (line, true));
        match session.run(line) {
            Ok(true) => {}
            Ok(false) => break,
            Err(Failure::Lost) => return Err("Connection closed".into()),
            Err(Failure::Command(why)) => {
                let _ = io::stdout().flush();
                if !why.is_empty() {
                    eprintln!("{why}");
                }
                if is_batch && !may_fail {
                    has_failed = true;
                    break;
                }
            }
        }
    }
    session.sftp.end();
    Ok(!has_failed)
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1).map(OsStringExt::into_vec).collect()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(255)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_have_words() {
        assert_eq!(
            words("get 'a b' c\\ d \"e\\\"\" # x").unwrap(),
            ["get", "a b", "c d", "e\""]
        );
        assert_eq!(words("put '' x#y").unwrap(), ["put", "", "x#y"]);
        assert!(words("get 'a").is_err() && words("  ").unwrap().is_empty());
    }
}
