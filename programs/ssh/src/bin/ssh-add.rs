//! `ssh-add`: gives private keys to `ssh-agent`, and shows or removes those that it has.

use std::{
    env, fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
};

use ristux_programs::describe;
use ristux_ssh::{
    agent::{self, Agent},
    keys::{BadFile, PrivateKey, PublicKey},
    prompt::ask,
    wire::forget,
};

const USAGE: &str = "\
usage: ssh-add [-cDdkLlqvXx] [-t life] [file ...]
       ssh-add -T pubkey ...
";

#[derive(Default)]
struct Arguments {
    /// What to do instead of adding: one of `lLdDxXT`.
    what: Option<char>,
    confirms: bool,
    is_quiet: bool,
    life: Option<u32>,
    files: Vec<String>,
}

impl Arguments {
    fn read() -> Result<Self, String> {
        let mut found = Self::default();
        let mut words = env::args().skip(1).peekable();
        while let Some(word) = words.next_if(|word| word.starts_with('-') && word != "-") {
            if word == "--" {
                break;
            }
            let mut rest = &word[1..];
            while let Some(letter) = rest.chars().next() {
                rest = &rest[letter.len_utf8()..];
                match letter {
                    'l' | 'L' | 'd' | 'D' | 'x' | 'X' | 'T' => found.what = Some(letter),
                    'c' => found.confirms = true,
                    'q' => found.is_quiet = true,
                    // There are no certificates here, and nothing more to say.
                    'k' | 'v' => {}
                    't' => {
                        let value = match std::mem::take(&mut rest) {
                            "" => words.next().ok_or(USAGE)?,
                            value => value.to_owned(),
                        };
                        let life = agent::seconds(&value);
                        found.life = Some(life.ok_or("Invalid lifetime")?);
                    }
                    _ => return Err(format!("unknown option -- {letter}\n{USAGE}")),
                }
            }
        }
        found.files = words.collect();
        Ok(found)
    }

    fn say(&self, text: &str) {
        if !self.is_quiet {
            eprintln!("{text}");
        }
    }

    /// The files that were named, or the usual ones that are there.
    fn files(&self) -> (Vec<String>, bool) {
        if !self.files.is_empty() {
            return (self.files.clone(), true);
        }
        let home = env::var("HOME").unwrap_or_else(|_| "/".into());
        let usual = ["rsa", "ecdsa", "ed25519"].map(|kind| format!("{home}/.ssh/id_{kind}"));
        let there = usual.into_iter().filter(|path| Path::new(path).exists());
        (there.collect(), false)
    }

    fn add(&self, agent: &mut Agent, path: &str) -> Result<(), String> {
        let mut text = String::new();
        if path == "-" {
            io::stdin()
                .read_to_string(&mut text)
                .map_err(|err| describe(&err))?;
        } else {
            let info = fs::metadata(path).map_err(|err| format!("{path}: {}", describe(&err)))?;
            // SAFETY: This only asks.
            let own = unsafe { libc::getuid() };
            if info.mode() & 0o077 != 0 && info.uid() == own {
                let line = "@".repeat(59);
                return Err(format!(
                    "{line}\n@         WARNING: UNPROTECTED PRIVATE KEY FILE!          @\n{line}\n\
                    Permissions 0{:o} for '{path}' are too open.\n\
                    It is required that your private key files are NOT accessible by others.\n\
                    This private key will be ignored.",
                    info.mode() & 0o777
                ));
            }
            text = fs::read_to_string(path).map_err(|err| format!("{path}: {}", describe(&err)))?;
        }
        let shown = if path == "-" { "(stdin)" } else { path };
        let mut password: Option<String> = None;
        let mut key = loop {
            match PrivateKey::parse(&text, password.as_deref()) {
                Ok(key) => break key,
                Err(BadFile::NotSupported(why)) => {
                    return Err(format!("Error loading key \"{shown}\": {why}"));
                }
                Err(BadFile::NeedsPassword) => {
                    let question = match password {
                        None => format!("Enter passphrase for {shown}: "),
                        Some(_) => format!("Bad passphrase, try again for {shown}: "),
                    };
                    let new = ask(&question, false).filter(|new| !new.is_empty());
                    password = Some(new.ok_or("")?);
                }
            }
        };
        forget(&mut text.into_bytes());
        password
            .into_iter()
            .for_each(|password| forget(&mut password.into_bytes()));
        if key.comment.is_empty() {
            key.comment = shown.to_owned();
        }
        agent
            .add(&key, self.life, self.confirms)
            .map_err(|err| format!("Could not add identity \"{shown}\": {err}"))?;
        self.say(&format!("Identity added: {shown} ({})", key.comment));
        if let Some(life) = self.life {
            self.say(&format!("Lifetime set to {life} seconds"));
        }
        if self.confirms {
            self.say("The user must confirm each use of the key");
        }
        Ok(())
    }

    fn remove(&self, agent: &mut Agent, path: &str) -> Result<(), String> {
        let (key, comment) = public(path)?;
        agent
            .remove(&key)
            .map_err(|err| format!("Could not remove identity \"{path}\": {err}"))?;
        let kind = key.short_kind();
        self.say(&format!("Identity removed: {path} {kind} ({comment})"));
        Ok(())
    }

    fn lock(&self, agent: &mut Agent, is_locked: bool) -> Result<(), String> {
        let password = ask("Enter lock password: ", false).ok_or("there is no terminal")?;
        if is_locked && ask("Again: ", false).as_ref() != Some(&password) {
            return Err("Passwords do not match.".into());
        }
        let result = agent.lock(&password, is_locked);
        forget(&mut password.into_bytes());
        let what = if is_locked { "lock" } else { "unlock" };
        result.map_err(|err| format!("Failed to {what} agent: {err}"))?;
        self.say(&format!("Agent {what}ed."));
        Ok(())
    }
}

/// The public key that belongs to a file, or that is in it.
fn public(path: &str) -> Result<(PublicKey, String), String> {
    let read = |path: &str| {
        let text = fs::read_to_string(path).ok()?;
        let mut words = text.trim_end().splitn(3, ' ');
        let key = PublicKey::from_text(words.next()?, words.next()?)?;
        Some((key, words.next().unwrap_or_default().to_owned()))
    };
    read(&format!("{path}.pub"))
        .or_else(|| read(path))
        .ok_or_else(|| match fs::metadata(path) {
            Ok(_) => format!("Bad key file {path}: invalid format"),
            Err(err) => format!("Bad key file {path}: {}", describe(&err)),
        })
}

fn list(agent: &mut Agent, is_short: bool) -> Result<ExitCode, String> {
    let keys = agent
        .keys()
        .map_err(|err| format!("error fetching identities: {err}"))?;
    if keys.is_empty() {
        println!("The agent has no identities.");
        return Ok(ExitCode::FAILURE);
    }
    for (key, comment) in keys {
        // What an agent says can come from another computer.
        let comment: String = comment.chars().filter(|c| !c.is_control()).collect();
        match is_short {
            true => println!(
                "{} {} {comment} ({})",
                key.bits(),
                key.fingerprint(),
                key.short_kind()
            ),
            false => println!("{} {comment}", key.text()),
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Whether the agent can sign with a key.
fn test(agent: &mut Agent, path: &str) -> Result<(), String> {
    let (key, _) = public(path)?;
    let data: [u8; 32] = ristux_ssh::wire::random().map_err(|err| err.to_string())?;
    let way = key.signatures()[0];
    let signature = agent.sign(&key, way, &data);
    let is_right = signature.and_then(|signature| key.verify(way, &signature, &data));
    is_right.map_err(|err| format!("Agent signature failed for {path}: {err}"))
}

fn run() -> Result<ExitCode, String> {
    let arguments = Arguments::read()?;
    let mut agent = match Agent::of_environment() {
        None => {
            eprintln!("Could not open a connection to your authentication agent.");
            return Ok(ExitCode::from(2));
        }
        Some(Err(err)) => {
            eprintln!("Error connecting to agent: {}", describe(&err));
            return Ok(ExitCode::from(2));
        }
        Some(Ok(agent)) => agent,
    };
    match arguments.what {
        Some(letter @ ('l' | 'L')) => return list(&mut agent, letter == 'l'),
        Some('D') => {
            agent
                .remove_all()
                .map_err(|err| format!("Failed to remove all identities: {err}"))?;
            arguments.say("All identities removed.");
            return Ok(ExitCode::SUCCESS);
        }
        Some(letter @ ('x' | 'X')) => {
            arguments.lock(&mut agent, letter == 'x')?;
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    let (files, are_named) = arguments.files();
    let mut status = ExitCode::SUCCESS;
    if files.is_empty() {
        status = ExitCode::FAILURE;
    }
    let mut done = 0;
    for path in &files {
        let result = match arguments.what {
            Some('T') => test(&mut agent, path),
            Some(_) => arguments.remove(&mut agent, path),
            None => arguments.add(&mut agent, path),
        };
        match result {
            Ok(()) => done += 1,
            Err(why) => {
                if !why.is_empty() {
                    eprintln!("{why}");
                }
                status = ExitCode::FAILURE;
            }
        }
    }
    // One of the usual keys is enough.
    if !are_named && done > 0 {
        status = ExitCode::SUCCESS;
    }
    Ok(status)
}

fn main() -> ExitCode {
    run().unwrap_or_else(|why| {
        eprint!("{why}{}", if why.ends_with('\n') { "" } else { "\n" });
        ExitCode::FAILURE
    })
}
