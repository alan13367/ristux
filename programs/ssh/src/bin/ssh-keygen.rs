//! `ssh-keygen` makes keys, and looks after those of others.

use std::{
    env,
    fs::{self, File},
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use ristux_programs::{accounts::Account, args::Known, describe};
use ristux_ssh::{
    keys::{BadFile, PrivateKey, PublicKey},
    known,
    prompt::ask,
    transport::{Side, Transport},
    wire::Error,
};

const KNOWN: Known = Known {
    short: "AaBb:C:cE:e:F:f:Hhi:LlN:P:pqR:t:vyZ:",
    long: &[],
    stops_early: false,
};

const USAGE: &str = "\
usage: ssh-keygen [-q] [-t ed25519] [-N new_passphrase] [-C comment] [-f output_keyfile]
       ssh-keygen -p [-f keyfile] [-P old_passphrase] [-N new_passphrase]
       ssh-keygen -y [-f input_keyfile] [-P passphrase]
       ssh-keygen -l [-f input_keyfile]
       ssh-keygen -F hostname [-l] [-f known_hosts_file]
       ssh-keygen -R hostname [-f known_hosts_file]
       ssh-keygen -A";

fn home() -> PathBuf {
    env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from)
}

/// A new password, twice.
fn ask_new(what: &str) -> Result<String, String> {
    const NO_TERMINAL: &str = "there is no terminal to ask for a passphrase; use -N ''";
    loop {
        let first =
            ask(&format!("Enter {what} (empty for no passphrase): "), false).ok_or(NO_TERMINAL)?;
        let second = ask("Enter same passphrase again: ", false).ok_or(NO_TERMINAL)?;
        if first == second {
            return Ok(first);
        }
        eprintln!("Passphrases do not match.  Try again.");
    }
}

fn load(path: &Path, password: Option<String>) -> Result<PrivateKey, String> {
    let shown = path.display();
    let text = fs::read_to_string(path).map_err(|err| format!("{shown}: {}", describe(&err)))?;
    match PrivateKey::parse(&text, password.as_deref()) {
        Ok(key) => return Ok(key),
        Err(BadFile::NotSupported(why)) => return Err(format!("Load key \"{shown}\": {why}")),
        Err(BadFile::NeedsPassword) if password.is_some() => {}
        Err(BadFile::NeedsPassword) => {
            let password = ask(&format!("Enter passphrase for \"{shown}\": "), false);
            if let Ok(key) = PrivateKey::parse(&text, password.as_deref()) {
                return Ok(key);
            }
        }
    }
    Err(format!(
        "Load key \"{shown}\": incorrect passphrase supplied to decrypt private key"
    ))
}

fn write(path: &Path, text: &str, mode: u32) -> Result<(), String> {
    // Never for a moment readable by others: a new file takes the place of the old one.
    let new = PathBuf::from(format!("{}.new", path.display()));
    let write = || {
        let _ = fs::remove_file(&new);
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&new)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&new, path)
    };
    write().map_err(|err| {
        format!(
            "Saving key \"{}\" failed: {}",
            path.display(),
            describe(&err)
        )
    })
}

fn public_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.pub", path.display()))
}

fn save(key: &PrivateKey, path: &Path, password: &str) -> Result<(), String> {
    write(
        path,
        &key.to_file(password).map_err(|err| err.to_string())?,
        0o600,
    )?;
    write(
        &public_path(path),
        &format!("{} {}\n", key.public.text(), key.comment),
        0o644,
    )
}

fn comment() -> String {
    // SAFETY: This only asks.
    let user = Account::by_id(unsafe { libc::getuid() }).map(|account| account.name);
    let host = fs::read_to_string("/etc/hostname").unwrap_or_default();
    let host = if host.trim().is_empty() {
        "ristux"
    } else {
        host.trim()
    };
    format!("{}@{host}", user.unwrap_or_else(|| "user".into()))
}

/// The keys in a file of any kind: private, public, or `known_hosts` and `authorized_keys`.
fn keys_in(path: &Path) -> Result<Vec<(PublicKey, String)>, String> {
    let shown = path.display();
    let failed = |err| format!("{shown}: {}", describe(&err));
    let text = if path == Path::new("-") {
        std::io::read_to_string(std::io::stdin()).map_err(failed)?
    } else {
        fs::read_to_string(path).map_err(failed)?
    };
    if text.contains("PRIVATE KEY-----") {
        let public = public_path(path);
        if public.exists() {
            return keys_in(&public);
        }
        let key = load(path, None)?;
        return Ok(vec![(key.public, key.comment)]);
    }
    let mut found = Vec::new();
    for line in text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
    {
        let words: Vec<_> = line.split_whitespace().collect();
        let mut pairs = words.windows(2).enumerate();
        let key = pairs.find_map(|(at, pair)| Some((at, PublicKey::from_text(pair[0], pair[1])?)));
        if let Some((at, key)) = key {
            let comment = words[at + 2..].join(" ");
            let comment = if comment.is_empty() && at > 0 {
                words[at - 1].to_owned()
            } else {
                comment
            };
            found.push((key, comment));
        }
    }
    if found.is_empty() {
        Err(format!("{shown} is not a public key file."))
    } else {
        Ok(found)
    }
}

fn show(key: &PublicKey, comment: &str) {
    let comment = if comment.is_empty() {
        "no comment"
    } else {
        comment
    };
    println!(
        "{} {} {comment} ({})",
        key.bits(),
        key.fingerprint(),
        key.short_kind()
    );
}

/// The keys of this computer, which `sshd` needs.
fn make_host_keys() -> Result<(), String> {
    let path = Path::new("/etc/ssh/ssh_host_ed25519_key");
    if path.exists() {
        return Ok(());
    }
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)
            .map_err(|err| format!("{}: {}", directory.display(), describe(&err)))?;
    }
    println!("ssh-keygen: generating new host keys: ED25519");
    let key = PrivateKey::generate(&comment()).map_err(|err| err.to_string())?;
    save(&key, path, "")
}

fn make(
    path: Option<PathBuf>,
    password: Option<String>,
    comment_text: Option<String>,
    is_quiet: bool,
) -> Result<(), String> {
    if !is_quiet {
        println!("Generating public/private ed25519 key pair.");
    }
    let path = match path {
        Some(path) => path,
        None => {
            let usual = home().join(".ssh/id_ed25519");
            let answer = ask(
                &format!(
                    "Enter file in which to save the key ({}): ",
                    usual.display()
                ),
                true,
            );
            answer
                .filter(|answer| !answer.is_empty())
                .map_or(usual, PathBuf::from)
        }
    };
    if let Some(directory) = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty() && !directory.exists())
    {
        let made = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory);
        made.map_err(|err| {
            format!(
                "Could not create directory '{}': {}",
                directory.display(),
                describe(&err)
            )
        })?;
    }
    if path.exists() {
        println!("{} already exists.", path.display());
        let answer = ask("Overwrite (y/n)? ", true).unwrap_or_default();
        if !answer.eq_ignore_ascii_case("y") && !answer.eq_ignore_ascii_case("yes") {
            return Err(String::new());
        }
    }
    let password = match password {
        Some(password) => password,
        None => ask_new(&format!("passphrase for \"{}\"", path.display()))?,
    };
    if !password.is_empty() && password.chars().count() < 5 {
        return Err("Passphrase is too short (minimum five characters)".into());
    }
    let key = PrivateKey::generate(&comment_text.unwrap_or_else(comment))
        .map_err(|err| err.to_string())?;
    save(&key, &path, &password)?;
    if !is_quiet {
        println!("Your identification has been saved in {}", path.display());
        println!(
            "Your public key has been saved in {}",
            public_path(&path).display()
        );
        println!(
            "The key fingerprint is:\n{} {}",
            key.public.fingerprint(),
            key.comment
        );
    }
    Ok(())
}

fn run_keygen() -> Result<bool, String> {
    let found = KNOWN
        .parse(ristux_programs::args::all())
        .map_err(|err| format!("{err}\n{USAGE}"))?;
    if !found.rest.is_empty() {
        return Err(format!("Too many arguments.\n{USAGE}"));
    }
    let value = |letter: char| {
        let mut options = found.options.iter().rev();
        let value = options.find(|(own, _)| *own == letter)?.1.as_ref()?;
        Some(String::from_utf8_lossy(value).into_owned())
    };
    let has = |letter: char| found.options.iter().any(|(own, _)| *own == letter);
    let path = value('f').map(PathBuf::from);
    let own_key = || {
        path.clone()
            .unwrap_or_else(|| home().join(".ssh/id_ed25519"))
    };
    let known_file = || {
        path.clone()
            .unwrap_or_else(|| home().join(".ssh/known_hosts"))
    };
    if has('A') {
        return make_host_keys().map(|()| true);
    }
    if let Some(name) = value('R') {
        let path = known_file();
        let count = known::remove(&path, &name);
        let count =
            count.map_err(|err| format!("Cannot stat {}: {}", path.display(), describe(&err)))?;
        if count == 0 {
            println!("Host {name} not found in {}", path.display());
        } else {
            println!(
                "{} updated.\nOriginal contents retained as {}.old",
                path.display(),
                path.display()
            );
        }
        return Ok(true);
    }
    if let Some(name) = value('F') {
        let path = known_file();
        let entries = known::find(std::slice::from_ref(&path), &name);
        for entry in &entries {
            println!("# Host {name} found: line {}", entry.line);
            if has('l') {
                println!(
                    "{name} {} {}",
                    entry.key.short_kind(),
                    entry.key.fingerprint()
                );
            } else {
                println!("{name} {}", entry.key.text());
            }
        }
        return Ok(!entries.is_empty());
    }
    if has('l') {
        for (key, comment) in keys_in(&own_key())? {
            show(&key, &comment);
        }
        return Ok(true);
    }
    if has('y') {
        let key = load(&own_key(), value('P'))?;
        let comment = if key.comment.is_empty() {
            String::new()
        } else {
            format!(" {}", key.comment)
        };
        println!("{}{comment}", key.public.text());
        return Ok(true);
    }
    if has('p') {
        let path = own_key();
        let key = load(&path, value('P'))?;
        if key.public.short_kind() != "ED25519" {
            return Err("only the passphrase of ed25519 keys can be changed on Ristux".into());
        }
        println!("Key has comment '{}'", key.comment);
        let password = match value('N') {
            Some(password) => password,
            None => ask_new("new passphrase")?,
        };
        write(
            &path,
            &key.to_file(&password).map_err(|err| err.to_string())?,
            0o600,
        )?;
        println!("Your identification has been saved with the new passphrase.");
        return Ok(true);
    }
    if let Some(unknown) = ['i', 'e', 'H', 'L', 'B', 'c', 'Z']
        .iter()
        .find(|letter| has(**letter))
    {
        return Err(format!("-{unknown} is not supported on Ristux"));
    }
    if let Some(kind) = value('t').filter(|kind| kind != "ed25519") {
        return Err(format!(
            "keys of type {kind} can be used, but not made on Ristux; use -t ed25519"
        ));
    }
    make(path, value('N'), value('C'), has('q')).map(|()| true)
}

/// `ssh-keyscan` shows the keys of computers.
fn run_keyscan() -> Result<bool, String> {
    const KNOWN: Known = Known {
        short: "46cDHf:p:qT:t:v",
        long: &[],
        stops_early: false,
    };
    const USAGE: &str = "usage: ssh-keyscan [-Hq] [-p port] [-T timeout] [-t type] host ...";
    let found = KNOWN
        .parse(ristux_programs::args::all())
        .map_err(|err| format!("{err}\n{USAGE}"))?;
    let (mut port, mut time, mut is_quiet) = (22u16, 5u64, false);
    let mut kinds = vec!["ed25519".to_owned(), "ecdsa".into(), "rsa".into()];
    for (letter, value) in &found.options {
        let value = String::from_utf8_lossy(value.as_deref().unwrap_or_default());
        match letter {
            'p' => port = value.parse().map_err(|_| format!("Bad port '{value}'"))?,
            'T' => {
                time = value
                    .parse()
                    .map_err(|_| format!("Bad timeout '{value}'"))?
            }
            't' => kinds = value.split(',').map(str::to_owned).collect(),
            'q' => is_quiet = true,
            'f' => return Err("-f is not supported on Ristux".into()),
            _ => {}
        }
    }
    if found.rest.is_empty() {
        return Err(USAGE.into());
    }
    let mut has_failed = false;
    for host in &found.rest {
        let host = String::from_utf8_lossy(host);
        for kind in &kinds {
            match scan(&host, port, Duration::from_secs(time.max(1)), kind) {
                Ok(Some((version, key))) => {
                    if !is_quiet {
                        eprintln!("# {host}:{port} {version}");
                    }
                    println!("{} {}", known::name_of(&host, port), key.text());
                }
                Ok(None) => {}
                Err(why) => {
                    eprintln!("{host}: {why}");
                    has_failed = true;
                    break;
                }
            }
        }
    }
    Ok(!has_failed)
}

/// The version and the key of a server, unless it has none of this kind.
fn scan(
    host: &str,
    port: u16,
    time: Duration,
    kind: &str,
) -> Result<Option<(String, PublicKey)>, String> {
    let kind = match kind {
        "ed25519" => ristux_ssh::keys::ED25519,
        "ecdsa" => ristux_ssh::keys::P256_NAME,
        _ => ristux_ssh::keys::RSA,
    };
    let failed = |err: std::io::Error| describe(&err);
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|_| "Name or service not known")?
        .next();
    let mut stream = TcpStream::connect_timeout(&address.ok_or("Name or service not known")?, time)
        .map_err(failed)?;
    stream.set_read_timeout(Some(time)).map_err(failed)?;
    let found = std::rc::Rc::new(std::cell::RefCell::new(None));
    let place = found.clone();
    let check = Box::new(move |key: &PublicKey| {
        *place.borrow_mut() = Some(key.clone());
        Err(Error::Refused(String::new()))
    });
    let side = Side::Client {
        check,
        kinds: vec![kind.to_owned()],
    };
    let mut transport = Transport::new(side).map_err(|err| err.to_string())?;
    let mut buffer = [0; 4096];
    loop {
        stream.write_all(transport.output()).map_err(failed)?;
        transport.output().clear();
        match stream.read(&mut buffer).map_err(failed)? {
            0 => return Ok(None),
            count => transport.receive(&buffer[..count]),
        }
        match transport.next() {
            Ok(_) => {}
            Err(Error::Refused(_)) => break,
            Err(err) => return Err(err.to_string()),
        }
    }
    let key = found.borrow_mut().take().filter(|key| key.kind() == kind);
    Ok(key.map(|key| (transport.their_version().to_owned(), key)))
}

fn main() -> ExitCode {
    let name = env::args().next().unwrap_or_default();
    if !ristux_programs::http::tls::is_supported() {
        eprintln!("the processor of this computer is too old for the encryption");
        return ExitCode::from(255);
    }
    let result = if name.ends_with("ssh-keyscan") {
        run_keyscan()
    } else {
        run_keygen()
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            if !err.is_empty() {
                eprintln!("{err}");
            }
            ExitCode::from(if err.is_empty() { 1 } else { 255 })
        }
    }
}
