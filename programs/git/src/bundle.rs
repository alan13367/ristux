//! `git bundle`: a file with commits and references, to carry between repositories.

use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use gix::ObjectId;

use crate::{
    meter::Meter,
    repository::Git,
    stop::{About, Result, Stop, error, fatal},
    wire::is_watched,
    words::{Known, Style},
};

const START: &str = "# v2 git bundle\n";

const fn known(usage: &'static str, options: &'static str) -> Known {
    Known {
        usage,
        options,
        style: Style::Usual,
    }
}

const KNOWN: Known = known(
    "git bundle create [-q | --quiet | --progress]
                         [--version=<version>] <file> <git-rev-list-args>
   or: git bundle verify [-q | --quiet] <file>
   or: git bundle list-heads <file> [<refname>...]
   or: git bundle unbundle [--progress] <file> [<refname>...]
",
    "",
);

const CREATE: Known = known(
    "git bundle create [-q | --quiet | --progress]
                         [--version=<version>] <file> <git-rev-list-args>

    -q, --[no-]quiet      do not show progress meter
    --[no-]progress       show progress meter
    --[no-]version <n>    specify bundle format version
",
    "q/quiet /progress /version= /all /branches? /tags? /remotes? /not",
);

const VERIFY: Known = known(
    "git bundle verify [-q | --quiet] <file>

    -q, --[no-]quiet      do not show bundle details
",
    "q/quiet",
);

const LIST: Known = known("git bundle list-heads <file> [<refname>...]\n", "");

const UNPACK: Known = known(
    "git bundle unbundle [--progress] <file> [<refname>...]

    --[no-]progress       show progress meter
",
    "/progress",
);

/// What a bundle says before its pack.
struct Head {
    refs: Vec<(ObjectId, String)>,
    /// The commits that must be there already.
    needed: Vec<ObjectId>,
}

type Input = BufReader<Box<dyn Read>>;

pub fn run(words: &[String]) -> Result {
    let Some((command, words)) = words.split_first() else {
        return Err(KNOWN.wrong("need a subcommand"));
    };
    match command.as_str() {
        "create" => create(words),
        "verify" => verify(words),
        "list-heads" => list(words),
        "unbundle" => unpack(words),
        "-h" | "--help" => {
            println!("usage: {}", KNOWN.usage);
            Err(Stop::Status(129))
        }
        word => Err(KNOWN.wrong(&format!("unknown subcommand: `{word}'"))),
    }
}

pub fn is_bundle(path: &Path) -> bool {
    let mut start = [0; 15];
    let is_read = path.is_file()
        && File::open(path).is_ok_and(|mut file| file.read_exact(&mut start).is_ok());
    is_read && (&start == b"# v2 git bundle" || &start == b"# v3 git bundle")
}

fn open(path: &str) -> Result<(Head, Input)> {
    let input: Box<dyn Read> = match path {
        "-" => Box::new(std::io::stdin()),
        _ => match File::open(path) {
            Ok(file) => Box::new(file),
            Err(_) => return Err(Stop::Error(format!("could not open '{path}'"), 1)),
        },
    };
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    // Any other file could have one very long line.
    (&mut input).take(64).read_until(b'\n', &mut line)?;
    if !matches!(&line[..], b"# v2 git bundle\n" | b"# v3 git bundle\n") {
        let text = format!("'{path}' does not look like a v2 or v3 bundle file");
        return Err(Stop::Error(text, 1));
    }
    let mut head = Head {
        refs: Vec::new(),
        needed: Vec::new(),
    };
    loop {
        line.clear();
        (&mut input).take(1 << 16).read_until(b'\n', &mut line)?;
        let text = String::from_utf8_lossy(&line);
        let Some(text) = text.strip_suffix('\n') else {
            return error(format!("unrecognized header: {text}"));
        };
        if text.is_empty() {
            return Ok((head, input));
        }
        if let Some(ability) = text.strip_prefix('@') {
            if ability != "object-format=sha1" {
                return error(format!("unknown capability '{ability}'"));
            }
            continue;
        }
        let (is_needed, rest) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (id, name) = rest.split_once(' ').unwrap_or((rest, ""));
        match ObjectId::from_hex(id.as_bytes()) {
            Ok(id) if is_needed => head.needed.push(id),
            Ok(id) if !name.is_empty() => head.refs.push((id, name.to_owned())),
            _ => return error(format!("unrecognized header: {text}")),
        }
    }
}

fn check(git: &Git, head: &Head) -> Result {
    let is_missing = |id: &&ObjectId| !git.repo.has_object(**id);
    let missing: Vec<&ObjectId> = head.needed.iter().filter(is_missing).collect();
    if missing.is_empty() {
        return Ok(());
    }
    eprintln!("error: Repository lacks these prerequisite commits:");
    for id in missing {
        eprintln!("error: {id} ");
    }
    Err(Stop::Status(1))
}

fn create(words: &[String]) -> Result {
    let mut words = CREATE.read(words)?;
    if words.operands.is_empty() {
        return Err(CREATE.stopped("need a <file> argument"));
    }
    let path = words.operands.remove(0);
    let shift = |at: usize| at.saturating_sub(1);
    words.before_dashes = words.before_dashes.map(shift);
    words.places.iter_mut().for_each(|at| *at = shift(*at));
    if !matches!(words.value("version"), None | Some("2" | "3")) {
        return fatal(format!(
            "unsupported bundle version {}",
            words.value("version").unwrap_or_default()
        ));
    }
    let git = Git::open()?;
    let (tips, _) = git.split_words(&words)?;
    let ids = |is_hidden: bool| -> Vec<ObjectId> {
        let tips = tips.iter().filter(|tip| tip.is_hidden == is_hidden);
        tips.map(|tip| tip.id).collect()
    };
    let (objects, edge) = git.objects_and_edge(&ids(false), &ids(true))?;
    let mut text = String::new();
    match words.value("version") {
        Some("3") => text.push_str("# v3 git bundle\n@object-format=sha1\n"),
        _ => text.push_str(START),
    }
    for id in &edge {
        let commit = git.read_commit(*id)?;
        let (title, _) = crate::revisions::title_and_body(commit.message.as_slice().into());
        text.push_str(&format!("-{id} {title}\n"));
    }
    let mut has_refs = false;
    for tip in tips.iter().filter(|tip| !tip.is_hidden) {
        let word = tip.word.rsplit("..").next().unwrap_or(&tip.word);
        let name = match word {
            "HEAD" | "" => Some("HEAD".to_owned()),
            word => crate::plumbing::full_name(&git, word),
        };
        if let Some(name) = name {
            has_refs = true;
            text.push_str(&format!("{} {name}\n", tip.id));
        }
    }
    if !has_refs || objects.is_empty() {
        return fatal("Refusing to create empty bundle.");
    }
    text.push('\n');
    let shows = words.state("progress").unwrap_or(is_watched()) && !words.has("quiet");
    let meter = Meter::new(shows);
    if path == "-" {
        let mut out = std::io::stdout().lock();
        out.write_all(text.as_bytes())?;
        return git.write_pack(objects, &mut out, &meter);
    }
    // Whoever reads the old one meanwhile still gets all of it.
    let new = PathBuf::from(format!("{path}.lock"));
    let file = File::create_new(&new).about(format!("cannot create '{}'", new.display()))?;
    let mut out = std::io::BufWriter::new(file);
    let written = out
        .write_all(text.as_bytes())
        .map_err(Stop::from)
        .and_then(|()| git.write_pack(objects, &mut out, &meter))
        .and_then(|()| Ok(out.flush()?))
        .and_then(|()| Ok(fs::rename(&new, &path)?));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

fn verify(words: &[String]) -> Result {
    let words = VERIFY.read(words)?;
    let [path] = &words.operands[..] else {
        return Err(VERIFY.stopped("need a <file> argument"));
    };
    let (head, _) = open(path)?;
    let Ok(git) = Git::open() else {
        return error("need a repository to verify a bundle");
    };
    check(&git, &head)?;
    if !words.has("quiet") {
        let count = head.refs.len();
        match count {
            1 => println!("The bundle contains this ref:"),
            _ => println!("The bundle contains these {count} refs:"),
        }
        for (id, name) in &head.refs {
            println!("{id} {name}");
        }
        match head.needed.len() {
            0 => println!("The bundle records a complete history."),
            1 => println!("The bundle requires this ref:"),
            count => println!("The bundle requires these {count} refs:"),
        }
        for id in &head.needed {
            println!("{id} ");
        }
        println!("The bundle uses this hash algorithm: sha1");
    }
    eprintln!("{path} is okay");
    Ok(())
}

fn show(head: &Head, names: &[String]) {
    for (id, name) in &head.refs {
        let is_wanted = |wanted: &String| {
            let rest = name.strip_suffix(wanted.as_str());
            rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
        };
        if names.is_empty() || names.iter().any(is_wanted) {
            println!("{id} {name}");
        }
    }
}

fn list(words: &[String]) -> Result {
    let words = LIST.read(words)?;
    let Some((path, names)) = words.operands.split_first() else {
        return Err(LIST.stopped("need a <file> argument"));
    };
    show(&open(path)?.0, names);
    Ok(())
}

fn unpack(words: &[String]) -> Result {
    let words = UNPACK.read(words)?;
    let Some((path, names)) = words.operands.split_first() else {
        return Err(UNPACK.stopped("need a <file> argument"));
    };
    let (head, mut input) = open(path)?;
    let Ok(git) = Git::open() else {
        return fatal("Need a repository to unbundle.");
    };
    check(&git, &head)?;
    git.read_pack(&mut input, &Meter::new(words.has("progress")))?;
    show(&head, names);
    Ok(())
}

/// A repository with what is in a bundle, so that it can be fetched like any other. It is removed
/// in the end.
pub struct Unpacked {
    pub place: PathBuf,
}

impl Unpacked {
    pub fn new(path: &str) -> Result<Self> {
        let (head, mut input) = open(path)?;
        let own = Git::open().ok();
        if let Some(own) = &own {
            check(own, &head)?;
        }
        let place = std::env::temp_dir().join(format!("git-bundle-{}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&place)
            .about(format!("cannot create '{}'", place.display()))?;
        let unpacked = Self { place };
        let place = &unpacked.place;
        fs::create_dir_all(place.join("objects/info"))?;
        fs::create_dir_all(place.join("refs"))?;
        fs::write(place.join("config"), "[core]\n\tbare = true\n")?;
        if let Some(own) = &own {
            let objects = own.repo.common_dir().join("objects").canonicalize()?;
            let line = format!("{}\n", objects.display());
            fs::write(place.join("objects/info/alternates"), line)?;
        }
        let mut refs = head.refs;
        refs.sort_by(|one, other| one.1.cmp(&other.1));
        let mut text = "# pack-refs with: sorted \n".to_owned();
        let at = refs
            .iter()
            .find(|(_, name)| name == "HEAD")
            .map(|(id, _)| *id);
        for (id, name) in refs.iter().filter(|(_, name)| name.starts_with("refs/")) {
            text.push_str(&format!("{id} {name}\n"));
        }
        fs::write(place.join("packed-refs"), text)?;
        let first = match at {
            Some(id) => format!("{id}\n"),
            None => "ref: refs/heads/no-head-in-bundle\n".into(),
        };
        fs::write(place.join("HEAD"), first)?;
        let git = Git::at(place)?;
        git.read_pack(&mut input, &Meter::new(false))?;
        Ok(unpacked)
    }
}

impl Drop for Unpacked {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.place);
    }
}
