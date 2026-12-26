//! `make`: runs the commands for files that are older than what they are made from, as GNU make.

mod build;
mod files;
mod jobs;
mod options;
mod read;
mod variables;

use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    process::ExitCode,
};

use files::Times;
use options::Options;
use read::{Pattern, Target};
use variables::{Assignment, Operator, Scope, Variable};

/// Why it ends early: a message, and the exit status.
#[derive(Debug)]
pub struct Error {
    pub text: String,
    pub status: u8,
}

pub fn fail(text: impl Into<String>) -> Error {
    Error {
        text: text.into(),
        status: 2,
    }
}

/// The message of the system without its number.
pub fn reason(error: &io::Error) -> String {
    let text = error.to_string();
    text.split(" (os error").next().unwrap_or(&text).into()
}

pub fn words(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split_ascii_whitespace()
}

/// Where a line is.
#[derive(Clone, Debug, Default)]
pub struct Place {
    pub file: String,
    pub line: usize,
}

/// Where a variable comes from. Later ones are stronger.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Origin {
    Default,
    Environment,
    #[default]
    File,
    /// With `-e`.
    StrongEnvironment,
    CommandLine,
    Override,
    Automatic,
}

impl Origin {
    fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Environment => "environment",
            Self::File => "file",
            Self::StrongEnvironment => "environment override",
            Self::CommandLine => "command line",
            Self::Override => "override",
            Self::Automatic => "automatic",
        }
    }

    /// Whether an assignment from `other` leaves this one alone.
    fn is_stronger(self, other: Self) -> bool {
        let is_fixed = matches!(
            self,
            Self::StrongEnvironment | Self::CommandLine | Self::Override
        );
        is_fixed && (self as u8) > (other as u8)
    }
}

/// All that is known from the makefiles and the command line.
#[derive(Default)]
pub struct Make {
    pub options: Options,
    pub variables: HashMap<String, Variable>,
    /// Of functions, and of the target that is being made.
    pub scopes: Vec<Scope>,
    /// Variables whose value is being worked out.
    pub expanding: Vec<String>,
    pub place: Place,
    pub targets: HashMap<String, Target>,
    pub patterns: Vec<Pattern>,
    pub pattern_variables: Vec<(String, Assignment)>,
    pub suffixes: Vec<String>,
    /// From `vpath`.
    pub paths: Vec<(String, Vec<String>)>,
    /// Files that a rule needs by name.
    pub mentioned: HashSet<String>,
    pub makefiles: Vec<String>,
    /// Those that were not there: the place that wants them, the reason, and whether that matters.
    pub missing: Vec<(String, Place, String, bool)>,
    pub has_second_expansion: bool,
    pub exports_all: bool,
    pub has_own_goal: bool,
    pub times: Times,
}

/// Variables that are there without any makefile.
const VARIABLES: &[(&str, &str)] = &[
    ("AR", "ar"),
    ("ARFLAGS", "-rv"),
    ("AS", "as"),
    ("CC", "cc"),
    ("CXX", "g++"),
    ("CPP", "$(CC) -E"),
    ("LD", "ld"),
    ("RM", "rm -f"),
    ("OUTPUT_OPTION", "-o $@"),
    ("COMPILE.c", "$(CC) $(CFLAGS) $(CPPFLAGS) $(TARGET_ARCH) -c"),
    (
        "COMPILE.cc",
        "$(CXX) $(CXXFLAGS) $(CPPFLAGS) $(TARGET_ARCH) -c",
    ),
    ("COMPILE.cpp", "$(COMPILE.cc)"),
    ("COMPILE.C", "$(COMPILE.cc)"),
    ("COMPILE.s", "$(AS) $(ASFLAGS) $(TARGET_MACH)"),
    (
        "COMPILE.S",
        "$(CC) $(ASFLAGS) $(CPPFLAGS) $(TARGET_MACH) -c",
    ),
    (
        "LINK.c",
        "$(CC) $(CFLAGS) $(CPPFLAGS) $(LDFLAGS) $(TARGET_ARCH)",
    ),
    (
        "LINK.cc",
        "$(CXX) $(CXXFLAGS) $(CPPFLAGS) $(LDFLAGS) $(TARGET_ARCH)",
    ),
    ("LINK.cpp", "$(LINK.cc)"),
    ("LINK.o", "$(CC) $(LDFLAGS) $(TARGET_ARCH)"),
    ("MAKE", "$(MAKE_COMMAND)"),
];

/// Rules that are there without any makefile: the target, what it needs, and the command.
const RULES: &[(&str, &str, &str)] = &[
    ("%", "%.o", "$(LINK.o) $^ $(LOADLIBES) $(LDLIBS) -o $@"),
    ("%", "%.c", "$(LINK.c) $^ $(LOADLIBES) $(LDLIBS) -o $@"),
    ("%", "%.cc", "$(LINK.cc) $^ $(LOADLIBES) $(LDLIBS) -o $@"),
    ("%", "%.cpp", "$(LINK.cpp) $^ $(LOADLIBES) $(LDLIBS) -o $@"),
    ("%.o", "%.c", "$(COMPILE.c) $(OUTPUT_OPTION) $<"),
    ("%.o", "%.cc", "$(COMPILE.cc) $(OUTPUT_OPTION) $<"),
    ("%.o", "%.cpp", "$(COMPILE.cpp) $(OUTPUT_OPTION) $<"),
    ("%.o", "%.C", "$(COMPILE.C) $(OUTPUT_OPTION) $<"),
    ("%.o", "%.s", "$(COMPILE.s) -o $@ $<"),
    ("%.o", "%.S", "$(COMPILE.S) -o $@ $<"),
    ("%", "%.sh", "cat $< >$@  \n chmod a+x $@"),
];

const SUFFIXES: &str = ".out .a .ln .o .c .cc .C .cpp .p .f .F .m .r .y .l .ym .lm .s .S .mod .sym \
.def .h .info .dvi .tex .texinfo .texi .txinfo .w .ch .web .sh .elc .el";

impl Make {
    /// Everything that is there before the first makefile.
    fn new(options: &Options) -> Self {
        let mut make = Self {
            options: options.clone(),
            place: Place {
                file: "make".into(),
                line: 0,
            },
            ..Self::default()
        };
        if !options.has_no_variables {
            for (name, value) in VARIABLES {
                make.set_plain(name, value);
                if let Some(variable) = make.variables.get_mut(*name) {
                    variable.is_simple = false;
                }
            }
        }
        if !options.has_no_rules {
            make.suffixes = words(SUFFIXES).map(String::from).collect();
            make.set_plain("SUFFIXES", SUFFIXES);
            for (target, need, command) in RULES {
                let lines = command.split(" \n ").map(|line| (0, line.to_string()));
                make.patterns.push(Pattern {
                    targets: vec![(*target).into()],
                    needs: vec![(*need).into()],
                    order_only: Vec::new(),
                    is_late: false,
                    recipe: Some(std::rc::Rc::new(read::Recipe {
                        lines: lines.collect(),
                        file: "<builtin>".into(),
                    })),
                    is_terminal: false,
                    is_builtin: true,
                });
            }
        }
        let origin = if options.is_environment_strong {
            Origin::StrongEnvironment
        } else {
            Origin::Environment
        };
        for (name, value) in std::env::vars_os() {
            let (name, value) = (name.to_string_lossy(), value.to_string_lossy());
            if ["SHELL", "MAKEFLAGS", "MAKELEVEL"].contains(&&*name) {
                continue;
            }
            // A dollar in it means what it does in a makefile.
            let variable = Variable {
                value: value.into_owned(),
                is_simple: false,
                origin,
                is_exported: Some(true),
                place: None,
            };
            make.variables.insert(name.into_owned(), variable);
        }
        let here = std::env::current_dir().unwrap_or_default();
        let own = std::env::args().next().unwrap_or_else(|| "make".into());
        for (name, value) in [
            ("CURDIR", &*here.to_string_lossy()),
            ("MAKE_COMMAND", &*own),
            ("MAKE_VERSION", "4.4.1"),
            ("MAKE_HOST", "x86_64-unknown-linux-gnu"),
            ("MAKELEVEL", &options.level.to_string()),
            ("MAKEFILE_LIST", ""),
            (".SHELLFLAGS", "-c"),
            (".INCLUDE_DIRS", "/usr/local/include /usr/include"),
            (
                ".FEATURES",
                "target-specific order-only second-expansion else-if shortest-stem undefine oneshell \
                 nocomment grouped-target extra-prereqs jobserver check-symlink",
            ),
            ("SHELL", "/bin/sh"),
            ("MAKECMDGOALS", &options.goals.join(" ")),
            ("MAKEFLAGS", &options.flags_for_children()),
            ("MAKEOVERRIDES", &options.overrides()),
        ] {
            make.set_plain(name, value);
        }
        for (name, operator, value) in &options.assignments {
            let assignment = Assignment {
                name: name.clone(),
                operator: *operator,
                value: value.clone(),
                is_override: false,
                is_exported: Some(true),
                is_private: false,
            };
            let _ = make.assign(&assignment, Origin::CommandLine, false);
        }
        make.times.old.clone_from(&options.old_files);
        make.times.new.clone_from(&options.new_files);
        make
    }

    fn read_all(&mut self) -> Result<(), Error> {
        for text in self.options.texts.clone() {
            self.read_text(&text, Place::default())?;
        }
        let mut names = self.options.makefiles.clone();
        if names.is_empty() {
            let usual = ["GNUmakefile", "makefile", "Makefile"];
            let found = usual.iter().find(|name| files::time_of(name).is_some());
            names.extend(found.map(|name| (*name).into()));
        }
        for name in &names {
            self.read_file(name, true)?;
            if let Some((name, _, reason, _)) = self.missing.iter().find(|it| it.0 == *name) {
                eprintln!("make: {name}: {reason}");
            }
        }
        if let Some(flags) = self
            .variables
            .get("MAKEFLAGS")
            .filter(|it| it.origin == Origin::File)
        {
            let flags = flags.value.clone();
            let had_rules = !self.options.has_no_rules;
            self.options.add_flags(&flags);
            if had_rules && self.options.has_no_rules {
                self.patterns.retain(|it| !it.is_builtin);
                let usual: Vec<&str> = words(SUFFIXES).collect();
                self.suffixes.retain(|it| !usual.contains(&&**it));
            }
            let flags = self.options.flags_for_children();
            self.set_plain("MAKEFLAGS", &flags);
        }
        self.finish_reading();
        Ok(())
    }

    /// The names after a special target such as `.PHONY`.
    pub fn is_listed(&self, special: &str, name: &str) -> bool {
        let rules = self.targets.get(special).map(|it| &it.rules);
        let mut rules = rules.into_iter().flatten();
        rules.any(|rule| rule.needs.iter().any(|it| it == name))
    }

    /// Whether a special target is there without names, so that it counts for all.
    pub fn is_for_all(&self, special: &str) -> bool {
        let target = self.targets.get(special);
        target.is_some_and(|it| it.rules.iter().all(|rule| rule.needs.is_empty()))
    }
}

/// How `make` calls itself in messages.
pub fn name(level: u32) -> String {
    match level {
        0 => "make".into(),
        level => format!("make[{level}]"),
    }
}

/// Prints on the standard output, where commands write as well.
pub fn say(text: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{text}").and_then(|()| out.flush());
}

fn run() -> Result<u8, Error> {
    let options = match Options::read()? {
        options::Asked::Run(options) => *options,
        options::Asked::Text(text) => {
            print!("{text}");
            return Ok(0);
        }
    };
    for directory in &options.directories {
        std::env::set_current_dir(directory).map_err(|error| {
            let reason = reason(&error);
            let name = name(options.level);
            fail(format!("{name}: *** {directory}: {reason}.  Stop."))
        })?;
    }
    let tells_directory = options.tells_directory();
    let here = std::env::current_dir().unwrap_or_default();
    let name = name(options.level);
    if tells_directory {
        say(&format!("{name}: Entering directory '{}'", here.display()));
    }
    let result = make_all(&options);
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            let text = match error.text.strip_prefix("make: ") {
                Some(rest) => format!("{name}: {rest}"),
                None => error.text,
            };
            if !text.is_empty() {
                eprintln!("{text}");
            }
            error.status
        }
    };
    if tells_directory {
        say(&format!("{name}: Leaving directory '{}'", here.display()));
    }
    Ok(status)
}

fn make_all(options: &Options) -> Result<u8, Error> {
    let mut made = HashSet::new();
    // Makefiles can be made by their own rules, and are read again then.
    for round in 0.. {
        let mut make = Make::new(options);
        if round > 0 {
            make.set_plain("MAKE_RESTARTS", &round.to_string());
        }
        make.read_all()?;
        if make.remake_makefiles(&mut made)? && round < 100 {
            continue;
        }
        if options.prints_database {
            make.print_database();
        }
        let mut goals = options.goals.clone();
        if goals.is_empty() {
            let goal = make.value(".DEFAULT_GOAL")?;
            goals.extend(words(&goal).map(String::from));
        }
        if goals.is_empty() {
            let text = if make.makefiles.is_empty() {
                "make: *** No targets specified and no makefile found.  Stop."
            } else {
                "make: *** No targets.  Stop."
            };
            return Err(fail(text));
        }
        return make.build(&goals);
    }
    Ok(0)
}

impl Make {
    fn print_database(&self) {
        let mut names: Vec<_> = self.variables.iter().collect();
        names.sort_unstable_by_key(|(name, _)| *name);
        println!("# Variables\n");
        for (name, variable) in names {
            let sign = if variable.is_simple { ":=" } else { "=" };
            println!(
                "# {}\n{name} {sign} {}",
                variable.origin.name(),
                variable.value
            );
        }
        println!("\n# Files\n");
        let mut targets: Vec<_> = self.targets.iter().collect();
        targets.sort_unstable_by_key(|(name, _)| *name);
        for (name, target) in targets {
            for rule in &target.rules {
                println!("{name}: {}", rule.needs.join(" "));
                for (_, line) in rule.recipe.iter().flat_map(|it| &it.lines) {
                    println!("\t{line}");
                }
                println!();
            }
        }
    }
}

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(error) => {
            eprintln!("{}", error.text);
            ExitCode::from(error.status)
        }
    }
}

/// Splits `NAME=value` on the command line.
pub fn assignment_of(word: &str) -> Option<(String, Operator, String)> {
    let (name, operator, value) = variables::assignment(word)?;
    let is_name = !name.is_empty() && !name.contains(char::is_whitespace);
    is_name.then(|| (name.into(), operator, value.into()))
}
