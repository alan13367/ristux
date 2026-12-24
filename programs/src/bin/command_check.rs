//! Compares commands with what Linux does.
//!
//! `command_check FILE...` runs the commands in these files and compares the results with
//! those that are written there. `command_check --record FILE...` writes down the results
//! instead; that is done on Linux. `docs/commands.md` describes the files.

use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{fs::PermissionsExt, process::CommandExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

const TIME_LIMIT: Duration = Duration::from_secs(60);

/// A command, with what it writes to its standard output and its exit status.
#[derive(Default)]
struct Case {
    /// Comments and empty lines before it.
    before: String,
    /// What the shell runs first, without showing anything.
    first: String,
    command: String,
    output: Vec<u8>,
    status: i32,
}

/// The files that each command finds in its directory. A name with ` -> ` is a link, one
/// that ends with `/` a directory, and one with `*` at the end can be run.
const FILES: [(&str, &str); 26] = [
    (
        "fruits.txt",
        "apple\nbanana\ncherry\ndate\nelderberry\nfig\ngrape\n",
    ),
    ("numbers.txt", "10\n9\n2\n33\n1\n25\n9\n-4\n3.5\n"),
    (
        "people.csv",
        "name,age,city\nAda,36,London\nLinus,28,Helsinki\nGrace,85,New York\nKen,41,London\n",
    ),
    (
        "access.log",
        "2026-01-02 10:00:01 INFO server started on port 8080\n\
         2026-01-02 10:00:05 WARN slow request: GET /items took 1200ms\n\
         2026-01-02 10:01:12 ERROR database: connection refused (code 111)\n\
         2026-01-02 10:01:13 INFO retrying in 5s\n\
         2026-01-02 10:01:18 INFO connected\n\
         2026-01-02 10:02:40 ERROR request failed: POST /login status=500\n\
         2026-01-02 10:03:00 INFO GET / status=200\n",
    ),
    (
        "words.txt",
        "the quick brown fox\njumps over the lazy dog\nThe End\n\nfoo bar  baz\n\tindented line\n",
    ),
    (
        "passwd",
        "root:x:0:0:root:/root:/bin/sh\nada:x:1000:1000:Ada:/home/ada:/bin/sh\nken:x:1001:1000::/home/ken:/bin/false\n",
    ),
    ("empty", ""),
    ("no-newline", "last line without end"),
    ("crlf.txt", "one\r\ntwo\r\n"),
    ("utf8.txt", "héllo wörld\nnaïve café\n日本語\n"),
    ("binary", "\0\u{1}\u{2}binary\0data\u{7f}\n"),
    ("with space.txt", "spaces in the name\n"),
    (
        "data.json",
        "{\"name\": \"ristux\", \"version\": 3, \"tags\": [\"os\", \"rust\"], \"nested\": {\"a\": {\"b\": null}}}\n",
    ),
    (
        "old.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
    ),
    (
        "new.txt",
        "one\n2\nthree\nfour\nfive\nsix\nseven\nnew line\neight\n",
    ),
    ("script.sh*", "#!/bin/sh\necho \"script: $# $1\"\nexit 3\n"),
    ("link.txt -> fruits.txt", ""),
    (".hidden", "hidden file\n"),
    ("empty-dir/", ""),
    ("project/.git/HEAD", "ref: refs/heads/main\n"),
    ("project/.gitignore", "target/\n*.tmp\n"),
    (
        "project/Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    ),
    (
        "project/src/main.rs",
        "use std::env;\n\nmod util;\n\nfn main() {\n    // TODO: parse arguments\n    \
         let name = env::args().nth(1).unwrap_or_default();\n    println!(\"Hello, {name}!\");\n    \
         util::log(\"done\");\n}\n",
    ),
    (
        "project/src/util/mod.rs",
        "/// Writes a line.\npub fn log(text: &str) {\n    eprintln!(\"{text}\"); // TODO: levels\n}\n\n\
         #[cfg(test)]\nmod tests {\n    fn nothing() {}\n}\n",
    ),
    ("project/target/debug/demo.d", "TODO built file\n"),
    ("project/notes.tmp", "TODO temporary\n"),
];

fn parse(text: &[u8]) -> Vec<Case> {
    let mut cases: Vec<Case> = Vec::new();
    let (mut before, mut first) = (String::new(), String::new());
    for line in text.split_inclusive(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let (mark, rest) = line.split_at(line.len().min(2));
        let rest_text = || String::from_utf8_lossy(rest).into_owned();
        match (mark, cases.last_mut()) {
            (b"$ ", _) => cases.push(Case {
                before: std::mem::take(&mut before),
                first: first.clone(),
                command: rest_text(),
                ..Case::default()
            }),
            (b"> " | b">", Some(case)) => {
                case.command.push('\n');
                case.command.push_str(&rest_text());
            }
            (b"  ", Some(case)) => {
                case.output.extend_from_slice(rest);
                case.output.push(b'\n');
            }
            // The output ends without a line end.
            (b"\\", Some(case)) => drop(case.output.pop()),
            (b"= ", Some(case)) => case.status = rest_text().parse().unwrap_or(-1),
            _ => {
                if mark == b"% " {
                    first.push_str(&rest_text());
                    first.push('\n');
                }
                before.push_str(&String::from_utf8_lossy(line));
                before.push('\n');
            }
        }
    }
    cases
}

fn write_cases(cases: &[Case]) -> Vec<u8> {
    let mut text = Vec::new();
    for case in cases {
        text.extend_from_slice(case.before.as_bytes());
        for (index, line) in case.command.split('\n').enumerate() {
            let mark = if index == 0 { "$ " } else { "> " };
            text.extend_from_slice(format!("{mark}{line}").trim_end().as_bytes());
            text.push(b'\n');
        }
        if !case.output.is_empty() {
            let is_complete = case.output.ends_with(b"\n");
            let output = case.output.strip_suffix(b"\n").unwrap_or(&case.output);
            for line in output.split(|byte| *byte == b'\n') {
                text.extend_from_slice(b"  ");
                text.extend_from_slice(line);
                text.push(b'\n');
            }
            if !is_complete {
                text.extend_from_slice(b"\\\n");
            }
        }
        if case.status != 0 {
            text.extend_from_slice(format!("= {}\n", case.status).as_bytes());
        }
    }
    text
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            // A command may have taken away its own rights.
            fs::set_permissions(path, PermissionsExt::from_mode(0o755))?;
            fs::remove_dir_all(path)
        }
        _ => Ok(()),
    }
}

fn set_up(root: &Path) -> io::Result<()> {
    remove(root)?;
    fs::create_dir_all(root)?;
    // 2026-01-02 03:04:05 UTC
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_323_045);
    for (name, contents) in FILES {
        if let Some((link, target)) = name.split_once(" -> ") {
            std::os::unix::fs::symlink(target, root.join(link))?;
            continue;
        }
        if name.ends_with('/') {
            fs::create_dir_all(root.join(name))?;
            continue;
        }
        let path = root.join(name.trim_end_matches('*'));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&path)?;
        file.write_all(contents.as_bytes())?;
        let mode = if name.ends_with('*') { 0o755 } else { 0o644 };
        file.set_permissions(PermissionsExt::from_mode(mode))?;
        file.set_modified(time)?;
    }
    Ok(())
}

fn run(case: &Case, root: &Path) -> io::Result<(Vec<u8>, i32)> {
    set_up(root)?;
    let script = match case.first.is_empty() {
        true => case.command.clone(),
        false => format!("{{\n{}}} > /dev/null 2>&1\n{}", case.first, case.command),
    };
    let mut command = Command::new("bash");
    command
        .args(["-c", &script])
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", root)
        .env("TZ", "UTC")
        .env("LC_ALL", "C.UTF-8")
        .env("TERM", "dumb")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(match std::env::var_os("SHOW_ERRORS") {
            Some(_) => Stdio::inherit(),
            None => Stdio::null(),
        })
        .process_group(0);
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).map(|_| output)
    });
    let start = Instant::now();
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > TIME_LIMIT {
            // SAFETY: only a system call. The group is that of the command.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            child.wait()?;
            return Ok((b"(took too long)\n".to_vec(), -1));
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    };
    let output = reader.join().map_err(|_| io::ErrorKind::Other)??;
    let status = status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(-1);
    Ok((output, status))
}

/// Shows the lines from the first difference on.
fn show(name: &str, output: &[u8], other: &[u8], status: i32) {
    let lines = || output.split(|byte| *byte == b'\n');
    let same = lines()
        .zip(other.split(|byte| *byte == b'\n'))
        .take_while(|(a, b)| a == b)
        .count();
    println!("  {name}, line {} (status {status}):", same + 1);
    for line in lines().skip(same).take(6) {
        println!("    {}", String::from_utf8_lossy(line));
    }
}

/// Runs all commands of a file, several at once, and returns what they gave.
fn run_all(cases: &[Case], root: &Path) -> Vec<io::Result<(Vec<u8>, i32)>> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let workers = thread::available_parallelism().map_or(1, |count| count.get());
    thread::scope(|scope| {
        for worker in 0..workers {
            let (next, results) = (&next, &results);
            scope.spawn(move || {
                // All directories have the same length and name, as commands print them.
                let root = root.join(format!("{worker:02}")).join("work");
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(index) else {
                        break;
                    };
                    let result = run(case, &root);
                    if let Ok(mut results) = results.lock() {
                        results.push((index, result));
                    }
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap_or_default();
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

fn main() -> ExitCode {
    let mut files: Vec<String> = std::env::args().skip(1).collect();
    let is_recording = files.first().is_some_and(|name| name == "--record");
    if is_recording {
        files.remove(0);
    }
    if files.is_empty() {
        let mut names: Vec<PathBuf> = fs::read_dir("/usr/share/testdata/commands")
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        names.sort();
        files = names
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
    }
    let root = std::env::temp_dir().join(format!("command_check.{}", std::process::id()));
    let (mut passed, mut failed) = (0, 0);
    for file in &files {
        let mut cases = match fs::read(file) {
            Ok(text) => parse(&text),
            Err(err) => {
                println!("command_check: FAILED: {file}: {err}");
                failed += 1;
                continue;
            }
        };
        let results = run_all(&cases, &root);
        for (case, result) in cases.iter_mut().zip(results) {
            let (output, status) = match result {
                Ok(result) => result,
                Err(err) => (format!("(cannot run it: {err})\n").into_bytes(), -1),
            };
            if is_recording {
                (case.output, case.status) = (output, status);
            } else if (&output, status) == (&case.output, case.status) {
                passed += 1;
            } else {
                failed += 1;
                println!("command_check: FAILED: {}", case.command);
                show("Linux", &case.output, &output, case.status);
                show("here", &output, &case.output, status);
            }
        }
        if is_recording && let Err(err) = fs::write(file, write_cases(&cases)) {
            println!("command_check: {file}: {err}");
            return ExitCode::FAILURE;
        }
    }
    let _ = remove(&root);
    if !is_recording {
        println!("command_check: {passed} passed, {failed} failed");
    }
    ExitCode::from(u8::from(failed > 0))
}
