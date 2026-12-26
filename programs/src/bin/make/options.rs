//! The words behind `make`, and those of a `make` that has started this one.

use crate::{Error, assignment_of, fail, name, variables::Operator};

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub makefiles: Vec<String>,
    pub directories: Vec<String>,
    pub include_directories: Vec<String>,
    pub goals: Vec<String>,
    pub assignments: Vec<(String, Operator, String)>,
    /// From `--eval`.
    pub texts: Vec<String>,
    pub old_files: Vec<String>,
    pub new_files: Vec<String>,
    /// How many commands may run at the same time.
    pub jobs: usize,
    /// The pipe that all of them share.
    pub job_pipe: Option<(i32, i32)>,
    pub level: u32,
    pub is_dry: bool,
    pub is_silent: bool,
    pub keeps_going: bool,
    pub makes_all: bool,
    pub ignores_errors: bool,
    pub only_asks: bool,
    pub only_touches: bool,
    pub has_no_rules: bool,
    pub has_no_variables: bool,
    pub is_environment_strong: bool,
    pub prints_database: bool,
    pub warns_undefined: bool,
    pub is_tracing: bool,
    /// `-w`, or `--no-print-directory`.
    pub shows_directory: Option<bool>,
}

pub enum Asked {
    Run(Box<Options>),
    Text(String),
}

const HELP: &str = "\
Usage: make [options] [target] ...
Options:
  -B, --always-make           Unconditionally make all targets.
  -C DIRECTORY                Change to DIRECTORY before doing anything.
  -e, --environment-overrides Environment variables override makefiles.
  -f FILE                     Read FILE as a makefile.
  -h, --help                  Print this message and exit.
  -i, --ignore-errors         Ignore errors from recipes.
  -I DIRECTORY                Search DIRECTORY for included makefiles.
  -j [N], --jobs[=N]          Allow N jobs at once; infinite jobs with no arg.
  -k, --keep-going            Keep going when some targets can't be made.
  -n, --dry-run               Don't actually run any recipe; just print them.
  -o FILE, --old-file=FILE    Consider FILE to be very old and don't remake it.
  -p, --print-data-base       Print make's internal database.
  -q, --question              Run no recipe; exit status says if up to date.
  -r, --no-builtin-rules      Disable the built-in implicit rules.
  -R, --no-builtin-variables  Disable the built-in variable settings.
  -s, --silent, --quiet       Don't echo recipes.
  -S, --no-keep-going         Turns off -k.
  -t, --touch                 Touch targets instead of remaking them.
  --trace                     Print tracing information.
  -v, --version               Print the version number of make and exit.
  -w, --print-directory       Print the current directory.
  --no-print-directory        Turn off -w, even if it was turned on implicitly.
  -W FILE, --what-if=FILE     Consider FILE to be infinitely new.
  --warn-undefined-variables  Warn when an undefined variable is referenced.
  --eval=STRING               Evaluate STRING as a makefile statement.
";

/// Long names for letters. A `:` stands for a value, and `?` for one that can be missing.
const LONG: [(&str, char, &str); 36] = [
    ("always-make", 'B', ""),
    ("directory", 'C', ":"),
    ("debug", 'd', "?"),
    ("environment-overrides", 'e', ""),
    ("file", 'f', ":"),
    ("makefile", 'f', ":"),
    ("help", 'h', ""),
    ("ignore-errors", 'i', ""),
    ("include-dir", 'I', ":"),
    ("jobs", 'j', "?"),
    ("keep-going", 'k', ""),
    ("load-average", 'l', "?"),
    ("max-load", 'l', "?"),
    ("dry-run", 'n', ""),
    ("just-print", 'n', ""),
    ("recon", 'n', ""),
    ("old-file", 'o', ":"),
    ("assume-old", 'o', ":"),
    ("output-sync", 'O', "?"),
    ("print-data-base", 'p', ""),
    ("question", 'q', ""),
    ("no-builtin-rules", 'r', ""),
    ("no-builtin-variables", 'R', ""),
    ("silent", 's', ""),
    ("quiet", 's', ""),
    ("no-keep-going", 'S', ""),
    ("stop", 'S', ""),
    ("touch", 't', ""),
    ("version", 'v', ""),
    ("print-directory", 'w', ""),
    ("what-if", 'W', ":"),
    ("new-file", 'W', ":"),
    ("assume-new", 'W', ":"),
    ("check-symlink-times", 'L', ""),
    ("shuffle", 'd', "?"),
    ("jobserver-style", 'd', ":"),
];

impl Options {
    pub fn read() -> Result<Asked, Error> {
        let level = std::env::var("MAKELEVEL").ok();
        let mut options = Self {
            jobs: 1,
            level: level.and_then(|it| it.parse().ok()).unwrap_or(0),
            ..Self::default()
        };
        if let Ok(flags) = std::env::var("MAKEFLAGS") {
            options.add_flags(&flags);
        }
        let had_pipe = options.job_pipe;
        let args = std::env::args_os().skip(1);
        let args: Vec<String> = args.map(|it| it.to_string_lossy().into_owned()).collect();
        let jobs = std::mem::replace(&mut options.jobs, 0);
        if let Some(asked) = options.parse(&args, false)? {
            return Ok(asked);
        }
        if options.jobs == 0 {
            options.jobs = jobs;
        } else if had_pipe.is_some() {
            // It has its own number now.
            options.job_pipe = None;
        }
        Ok(Asked::Run(Box::new(options)))
    }

    /// Reads `MAKEFLAGS`: the letters come first, and variables after `--`.
    pub fn add_flags(&mut self, flags: &str) {
        let mut words: Vec<String> = vec![String::new()];
        let mut characters = flags.chars();
        while let Some(character) = characters.next() {
            match character {
                '\\' => {
                    let last = words.last_mut();
                    last.into_iter().for_each(|it| it.extend(characters.next()));
                }
                ' ' | '\t' => words.push(String::new()),
                character => words
                    .last_mut()
                    .into_iter()
                    .for_each(|it| it.push(character)),
            }
        }
        let is_letters = |word: &String| !word.starts_with('-') && !word.contains('=');
        if words
            .first()
            .is_some_and(|it| !it.is_empty() && is_letters(it))
        {
            words[0].insert(0, '-');
        }
        words.retain(|word| !word.is_empty() && word != "--");
        let _ = self.parse(&words, true);
    }

    /// The same for those that this one starts.
    pub fn flags_for_children(&self) -> String {
        let letters = [
            (self.makes_all, 'B'),
            (self.is_environment_strong, 'e'),
            (self.ignores_errors, 'i'),
            (self.keeps_going, 'k'),
            (self.is_dry, 'n'),
            (self.only_asks, 'q'),
            (self.has_no_rules, 'r'),
            (self.has_no_variables, 'R'),
            (self.is_silent, 's'),
            (self.only_touches, 't'),
            (self.shows_directory == Some(true), 'w'),
        ];
        let letters = letters.into_iter().filter(|(is_on, _)| *is_on);
        let mut flags: String = letters.map(|(_, letter)| letter).collect();
        for directory in &self.include_directories {
            flags.push_str(&format!(" -I{directory}"));
        }
        if self.jobs != 1 {
            let count = if self.jobs == usize::MAX {
                String::new()
            } else {
                self.jobs.to_string()
            };
            flags.push_str(&format!(" -j{count}"));
        }
        if let Some((read, write)) = self.job_pipe {
            flags.push_str(&format!(" --jobserver-auth={read},{write}"));
        }
        for (is_on, name) in [
            (self.shows_directory == Some(false), "no-print-directory"),
            (self.warns_undefined, "warn-undefined-variables"),
            (self.is_tracing, "trace"),
        ] {
            if is_on {
                flags.push_str(&format!(" --{name}"));
            }
        }
        if !self.assignments.is_empty() {
            flags.push_str(" -- ");
            flags.push_str(&self.overrides());
        }
        flags
    }

    /// The variables of the command line. The last one comes first, as with GNU.
    pub fn overrides(&self) -> String {
        let mut flags = String::new();
        {
            for (name, operator, value) in self.assignments.iter().rev() {
                let sign = match operator {
                    Operator::Recursive => "=",
                    Operator::Simple => ":=",
                    Operator::Immediate => ":::=",
                    Operator::Append => "+=",
                    Operator::IfUndefined => "?=",
                    Operator::Shell => "!=",
                };
                let text = format!("{name}{sign}{value}");
                if !flags.is_empty() {
                    flags.push(' ');
                }
                for character in text.chars() {
                    if [' ', '\t', '\\', '$'].contains(&character) {
                        flags.push(if character == '$' { '$' } else { '\\' });
                    }
                    flags.push(character);
                }
            }
        }
        flags
    }

    pub fn tells_directory(&self) -> bool {
        let is_usual = !self.is_silent && (self.level > 0 || !self.directories.is_empty());
        self.shows_directory.unwrap_or(is_usual)
    }

    fn parse(&mut self, args: &[String], is_inherited: bool) -> Result<Option<Asked>, Error> {
        let mut args = args.iter();
        let mut is_over = false;
        while let Some(arg) = args.next() {
            if let Some((name, operator, value)) = Some(arg)
                .filter(|it| is_over || !it.starts_with('-'))
                .and_then(|it| assignment_of(it))
            {
                self.assignments
                    .retain(|(it, ..)| *it != name || operator == Operator::Append);
                self.assignments.push((name, operator, value));
                continue;
            }
            if is_over || !arg.starts_with('-') || arg == "-" {
                self.goals
                    .push(arg.strip_prefix("./").unwrap_or(arg).into());
                continue;
            }
            if arg == "--" {
                is_over = true;
                continue;
            }
            if let Some(long) = arg.strip_prefix("--") {
                let (long, value) = match long.split_once('=') {
                    Some((long, value)) => (long, Some(value.to_string())),
                    None => (long, None),
                };
                match long {
                    "no-print-directory" => self.shows_directory = Some(false),
                    "warn-undefined-variables" => self.warns_undefined = true,
                    "trace" => self.is_tracing = true,
                    "jobserver-auth" | "jobserver-fds" => {
                        let value = value.unwrap_or_default();
                        let pair = value.split_once(',');
                        self.job_pipe =
                            pair.and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
                    }
                    "eval" => {
                        let text = value.or_else(|| args.next().cloned());
                        self.texts.push(text.unwrap_or_default());
                    }
                    _ => {
                        let mut found = LONG.iter().filter(|it| it.0.starts_with(long));
                        let exact = LONG.iter().find(|it| it.0 == long);
                        let Some((_, letter, kind)) = exact.or_else(|| found.next()) else {
                            if is_inherited {
                                continue;
                            }
                            let name = name(self.level);
                            eprint!("{name}: unrecognized option '--{long}'\n{HELP}");
                            return Err(fail(""));
                        };
                        let value = match *kind {
                            ":" => value.or_else(|| args.next().cloned()),
                            _ => value,
                        };
                        if let Some(asked) = self.option(*letter, value)? {
                            return Ok(Some(asked));
                        }
                    }
                }
                continue;
            }
            let letters = &arg[1..];
            for (at, letter) in letters.char_indices() {
                let rest = &letters[at + letter.len_utf8()..];
                let has_value = "CfIoW".contains(letter);
                // A number or nothing.
                let may_have = "jlO".contains(letter);
                if !has_value && !may_have {
                    if let Some(asked) = self.option(letter, None)? {
                        return Ok(Some(asked));
                    }
                    continue;
                }
                let mut value = Some(rest.to_string()).filter(|it| !it.is_empty());
                if value.is_none() && has_value {
                    value = args.next().cloned();
                    if value.is_none() {
                        let name = name(self.level);
                        eprint!("{name}: option requires an argument -- '{letter}'\n{HELP}");
                        return Err(fail(""));
                    }
                } else if value.is_none() && letter != 'O' {
                    let next = args.clone().next();
                    if next.is_some_and(|it| it.parse::<f64>().is_ok()) {
                        value = args.next().cloned();
                    }
                }
                if let Some(asked) = self.option(letter, value)? {
                    return Ok(Some(asked));
                }
                break;
            }
        }
        Ok(None)
    }

    fn option(&mut self, letter: char, value: Option<String>) -> Result<Option<Asked>, Error> {
        let text = value.clone().unwrap_or_default();
        match letter {
            'B' => self.makes_all = true,
            'C' => self.directories.push(text),
            'e' => self.is_environment_strong = true,
            'f' => self.makefiles.push(text),
            'h' => return Ok(Some(Asked::Text(HELP.into()))),
            'i' => self.ignores_errors = true,
            'I' => self.include_directories.push(text),
            'j' => {
                self.jobs = match value {
                    None => usize::MAX,
                    Some(text) => match text.trim().parse() {
                        Ok(count) if count > 0 => count,
                        _ => {
                            let text = "the '-j' option requires a positive integer argument";
                            let name = name(self.level);
                            eprint!("{name}: {text}\n{HELP}");
                            return Err(fail(""));
                        }
                    },
                }
            }
            'k' => self.keeps_going = true,
            'n' => self.is_dry = true,
            'o' => self.old_files.push(text),
            'p' => self.prints_database = true,
            'q' => self.only_asks = true,
            'r' => self.has_no_rules = true,
            'R' => (self.has_no_variables, self.has_no_rules) = (true, true),
            's' => self.is_silent = true,
            'S' => self.keeps_going = false,
            't' => self.only_touches = true,
            'v' => {
                let text =
                    "GNU Make 4.4.1\nThis is the make of Ristux, which works like that one.\n";
                return Ok(Some(Asked::Text(text.into())));
            }
            'w' => self.shows_directory = Some(true),
            'W' => self.new_files.push(text),
            // Load, order of output, and messages about the work of `make` itself.
            'l' | 'O' | 'd' | 'L' | 'm' | 'b' => {}
            letter => {
                let name = name(self.level);
                eprint!("{name}: invalid option -- '{letter}'\n{HELP}");
                return Err(fail(""));
            }
        }
        Ok(None)
    }
}
