//! `dig`, `host`, and `nslookup`.

use std::{
    io::{self, BufRead, ErrorKind, IsTerminal, Write},
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    time::Duration,
};

use ristux_programs::{args, dates, describe};

use crate::{
    Outcome,
    dns::{self, ANY, Answer, CNAME, OPT, Question, Record, Reply, SOA, Way},
};

const DIG_HELP: &str = "\
Usage: dig [@SERVER] [NAME] [TYPE] [CLASS] [OPTION]... [+SETTING]...
Ask a server about a name and show everything it says.

  -x ADDRESS     the name of an address
  -t TYPE        A, AAAA, MX, NS, TXT, SOA, SRV, CNAME, CAA, ANY, ...
  -q NAME        the name, if it looks like something else
  -p PORT        the port of the server (53)
  -c CLASS       IN, CH, or HS
  -f FILE        a question on each line of FILE
  -4, -6         reach the server only like this

  +short         only the values
  +noall +answer only the answers; also +question, +authority, +additional,
                 +comments, +stats, and +cmd, all of them with +no... as well
  +trace         go from the servers of the root to those that are responsible
  +tcp           with TCP at once
  +time=SECONDS, +tries=N   how long to wait, and how often to ask
  +dnssec, +norecurse, +cdflag, +noedns, +bufsize=N   what the server is told
  +search        try the ends of names in /etc/resolv.conf, too
  +multiline, +identify, +qr, +ignore, +nottlid, +noclass
";

const DIG_USAGE: &str = "Usage: dig [@SERVER] [NAME] [TYPE] [CLASS] [OPTION]... [+SETTING]...\nUse \"dig -h\" for all options";

/// What to ask, and what to show of the answer.
#[derive(Clone)]
struct Lookup {
    name: Option<String>,
    kind: u16,
    class: u16,
    server: Option<String>,
    port: u16,
    only: Option<u8>,
    is_short: bool,
    is_multiline: bool,
    is_trace: bool,
    is_identified: bool,
    uses_search: bool,
    shows_command: bool,
    shows_comments: bool,
    shows_question: bool,
    shows_answer: bool,
    shows_authority: bool,
    shows_additional: bool,
    shows_stats: bool,
    shows_ttl: bool,
    shows_class: bool,
    shows_request: bool,
    wants_recursion: bool,
    wants_proofs: bool,
    wants_checking_off: bool,
    wants_verified: bool,
    size: Option<u16>,
    way: Way,
    tries: u32,
}

impl Default for Lookup {
    fn default() -> Self {
        Self {
            name: None,
            kind: 1,
            class: 1,
            server: None,
            port: 53,
            only: None,
            is_short: false,
            is_multiline: false,
            is_trace: false,
            is_identified: false,
            uses_search: false,
            shows_command: true,
            shows_comments: true,
            shows_question: true,
            shows_answer: true,
            shows_authority: true,
            shows_additional: true,
            shows_stats: true,
            shows_ttl: true,
            shows_class: true,
            shows_request: false,
            wants_recursion: true,
            wants_proofs: false,
            wants_checking_off: false,
            wants_verified: true,
            size: Some(1232),
            way: Way {
                by_tcp: false,
                accepts_cut_off: false,
                time: Duration::from_secs(5),
            },
            tries: 3,
        }
    }
}

impl Lookup {
    /// Changes what a word such as `+noall` says. Nothing if there is no such setting.
    fn set(&mut self, text: &str) -> Option<()> {
        const NAMES: [&str; 40] = [
            "aaflag",
            "aaonly",
            "additional",
            "adflag",
            "all",
            "answer",
            "authority",
            "badcookie",
            "besteffort",
            "bufsize",
            "cdflag",
            "class",
            "cmd",
            "comments",
            "cookie",
            "crypto",
            "defname",
            "dnssec",
            "edns",
            "expire",
            "fail",
            "identify",
            "idnin",
            "idnout",
            "ignore",
            "multiline",
            "qr",
            "question",
            "recurse",
            "retry",
            "rrcomments",
            "search",
            "short",
            "stats",
            "subnet",
            "tcp",
            "time",
            "trace",
            "tries",
            "ttlid",
        ];
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (text, None),
        };
        let name = name.to_lowercase();
        let find = |name: &str| {
            let name = match name {
                "vc" => "tcp",
                "rec" | "rdflag" => "recurse",
                "do" => "dnssec",
                "nocrypto" => "crypto",
                "timeout" => "time",
                name => name,
            };
            let exact = NAMES.iter().find(|it| **it == name);
            exact
                .or_else(|| {
                    NAMES
                        .iter()
                        .find(|it| name.len() > 1 && it.starts_with(name))
                })
                .copied()
        };
        let (name, is_on) = match find(&name) {
            Some(name) => (name, true),
            None => (find(name.strip_prefix("no")?)?, false),
        };
        let number = || value.and_then(|it| it.parse::<u32>().ok());
        match name {
            "additional" => self.shows_additional = is_on,
            "answer" => self.shows_answer = is_on,
            "authority" => self.shows_authority = is_on,
            "comments" => self.shows_comments = is_on,
            "question" => self.shows_question = is_on,
            "stats" => self.shows_stats = is_on,
            "cmd" => self.shows_command = is_on,
            "all" => {
                for it in [
                    &mut self.shows_additional,
                    &mut self.shows_answer,
                    &mut self.shows_authority,
                    &mut self.shows_comments,
                    &mut self.shows_question,
                    &mut self.shows_stats,
                    &mut self.shows_command,
                ] {
                    *it = is_on;
                }
            }
            "short" => self.is_short = is_on,
            "multiline" => self.is_multiline = is_on,
            "trace" => {
                self.is_trace = is_on;
                self.wants_recursion = !is_on;
            }
            "identify" => self.is_identified = is_on,
            "search" | "defname" => self.uses_search = is_on,
            "qr" => self.shows_request = is_on,
            "ttlid" => self.shows_ttl = is_on,
            "class" => self.shows_class = is_on,
            "recurse" => self.wants_recursion = is_on,
            "dnssec" => {
                self.wants_proofs = is_on;
                self.size = self.size.or(Some(1232));
            }
            "cdflag" => self.wants_checking_off = is_on,
            "adflag" => self.wants_verified = is_on,
            "tcp" => self.way.by_tcp = is_on,
            "ignore" => self.way.accepts_cut_off = is_on,
            "edns" => self.size = is_on.then_some(1232),
            "bufsize" => self.size = Some(number().unwrap_or(1232).min(65_535) as u16),
            "time" => self.way.time = Duration::from_secs(number()?.clamp(1, 3600).into()),
            "tries" => self.tries = number()?.max(1),
            "retry" => self.tries = number()?.saturating_add(1),
            _ => {}
        }
        Some(())
    }

    fn question(&self, name: &str) -> Question {
        Question {
            name: name.to_owned(),
            kind: self.kind,
            class: self.class,
            wants_recursion: self.wants_recursion,
            wants_checking_off: self.wants_checking_off,
            wants_proofs: self.wants_proofs,
            wants_verified: self.wants_verified,
            size: self.size,
        }
    }

    /// The addresses of the servers to ask.
    fn servers(&self) -> Result<Vec<SocketAddr>, String> {
        let mut found: Vec<SocketAddr> = match &self.server {
            None => dns::settings()
                .servers
                .iter()
                .map(|it| (*it, self.port).into())
                .collect(),
            Some(name) => {
                let all = (name.as_str(), self.port).to_socket_addrs();
                let all =
                    all.map_err(|_| format!("couldn't get address for '{name}': not found"))?;
                all.collect()
            }
        };
        found.retain(|it| self.only.is_none_or(|only| it.is_ipv4() == (only == 4)));
        found.dedup();
        if found.is_empty() {
            Err("no servers could be reached".into())
        } else {
            Ok(found)
        }
    }

    /// Asks until somebody answers.
    fn ask(&self, name: &str, servers: &[SocketAddr]) -> Result<(SocketAddr, Reply), String> {
        for _ in 0..self.tries {
            for server in servers {
                match dns::ask(*server, &self.question(name), &self.way) {
                    Ok(reply) => return Ok((*server, reply)),
                    Err(err) if err.kind() == ErrorKind::InvalidInput => {
                        return Err(err.to_string());
                    }
                    Err(err) => {
                        let text = match err.kind() {
                            ErrorKind::TimedOut | ErrorKind::WouldBlock => "timed out".into(),
                            ErrorKind::UnexpectedEof => "end of file".into(),
                            _ => describe(&err).to_lowercase(),
                        };
                        println!(";; communications error to {}: {text}", place(*server));
                    }
                }
            }
        }
        Err(String::new())
    }

    /// The names to try, one after the other.
    fn names(&self, name: &str) -> Vec<String> {
        let settings = dns::settings();
        let full = |end: &String| format!("{name}.{end}.");
        if name.ends_with('.') || !self.uses_search {
            return vec![name.to_owned()];
        }
        let mut names: Vec<String> = settings.search.iter().map(full).collect();
        let at = if name.matches('.').count() >= settings.dots {
            0
        } else {
            names.len()
        };
        names.insert(at, name.to_owned());
        names
    }
}

fn place(server: SocketAddr) -> String {
    format!("{}#{}", server.ip(), server.port())
}

fn full(name: &str) -> String {
    if name.ends_with('.') {
        name.to_owned()
    } else {
        format!("{name}.")
    }
}

/// Fills a line with tabs up to a column.
fn pad(line: &mut String, column: usize) {
    let mut at = 0;
    for letter in line.chars() {
        at = if letter == '\t' {
            at / 8 * 8 + 8
        } else {
            at + 1
        };
    }
    if at >= column {
        line.push(' ');
    }
    while at < column {
        line.push('\t');
        at = at / 8 * 8 + 8;
    }
}

/// A time as people say it, such as `1 hour 30 minutes`.
fn spoken(mut seconds: u32) -> String {
    let mut parts = Vec::new();
    for (len, name) in [
        (604_800, "week"),
        (86_400, "day"),
        (3600, "hour"),
        (60, "minute"),
        (1, "second"),
    ] {
        let count = seconds / len;
        seconds %= len;
        if count > 0 {
            parts.push(format!(
                "{count} {name}{}",
                if count == 1 { "" } else { "s" }
            ));
        }
    }
    if parts.is_empty() {
        "0 seconds".into()
    } else {
        parts.join(" ")
    }
}

impl Lookup {
    fn row(&self, answer: &Answer, record: &Record) -> String {
        let mut line = record.name.clone();
        let value = answer.value(record);
        if self.is_multiline {
            pad(&mut line, 24);
            line += &format!("{} {}", record.ttl, dns::class_name(record.class));
            pad(&mut line, 32);
            line += &format!("{} ", dns::kind_name(record.kind));
            let words: Vec<&str> = value.split(' ').collect();
            if record.kind != SOA || words.len() != 7 {
                return line + &value;
            }
            line += &format!("{} {} (", words[0], words[1]);
            for (index, what) in ["serial", "refresh", "retry", "expire", "minimum"]
                .iter()
                .enumerate()
            {
                let number = words[index + 2];
                let time = match index {
                    0 => String::new(),
                    _ => format!(" ({})", spoken(number.parse().unwrap_or(0))),
                };
                line += &format!("\n\t\t\t\t{number:<10} ; {what}{time}");
            }
            return line + "\n\t\t\t\t)";
        }
        if self.shows_ttl {
            pad(&mut line, 24);
            line += &record.ttl.to_string();
        }
        if self.shows_class {
            pad(&mut line, 32);
            line += &dns::class_name(record.class);
        }
        pad(&mut line, 40);
        line += &dns::kind_name(record.kind);
        pad(&mut line, 48);
        line + &value
    }

    fn head(answer: &Answer) {
        const FLAGS: [(u16, &str); 7] = [
            (0x8000, "qr"),
            (0x400, "aa"),
            (0x200, "tc"),
            (0x100, "rd"),
            (0x80, "ra"),
            (0x20, "ad"),
            (0x10, "cd"),
        ];
        let kinds = ["QUERY", "IQUERY", "STATUS", "RESERVED3", "NOTIFY", "UPDATE"];
        let kind = kinds
            .get(usize::from(answer.flags >> 11 & 15))
            .unwrap_or(&"RESERVED");
        let state = dns::state_name(answer.state());
        println!(
            ";; ->>HEADER<<- opcode: {kind}, status: {state}, id: {}",
            answer.id
        );
        let flags = FLAGS.iter().filter(|it| answer.flags & it.0 != 0);
        let flags: String = flags.map(|it| format!(" {}", it.1)).collect();
        println!(
            ";; flags:{flags}; QUERY: {}, ANSWER: {}, AUTHORITY: {}, ADDITIONAL: {}",
            answer.questions.len(),
            answer.parts[0].len(),
            answer.parts[1].len(),
            answer.parts[2].len()
        );
    }

    fn sections(&self, answer: &Answer) {
        if self.shows_comments
            && let Some(it) = answer.parts[2].iter().find(|it| it.kind == OPT)
        {
            let flags = if it.ttl & 0x8000 != 0 { " do" } else { "" };
            println!(
                ";; OPT PSEUDOSECTION:\n; EDNS: version: {}, flags:{flags}; udp: {}",
                it.ttl >> 16 & 0xff,
                it.class
            );
        }
        if self.shows_question && !answer.questions.is_empty() {
            if self.shows_comments {
                println!(";; QUESTION SECTION:");
            }
            for (name, kind, class) in &answer.questions {
                let mut line = format!(";{name}");
                pad(&mut line, 32);
                line += &dns::class_name(*class);
                pad(&mut line, 40);
                println!("{line}{}", dns::kind_name(*kind));
            }
            if self.shows_comments {
                println!();
            }
        }
        let is_shown = [
            self.shows_answer,
            self.shows_authority,
            self.shows_additional,
        ];
        let titles = ["ANSWER", "AUTHORITY", "ADDITIONAL"];
        for ((part, is_shown), title) in answer.parts.iter().zip(is_shown).zip(titles) {
            let mut records = part.iter().filter(|it| it.kind != OPT).peekable();
            if !is_shown || records.peek().is_none() {
                continue;
            }
            if self.shows_comments {
                println!(";; {title} SECTION:");
            }
            for record in records {
                println!("{}", self.row(answer, record));
            }
            if self.shows_comments {
                println!();
            }
        }
    }

    fn show(&self, server: SocketAddr, reply: &Reply) {
        let answer = &reply.answer;
        if self.is_short {
            for record in &answer.parts[0] {
                let end = match self.is_identified {
                    true => format!(
                        " from server {} in {} ms.",
                        server.ip(),
                        reply.time.as_millis()
                    ),
                    false => String::new(),
                };
                println!("{}{end}", answer.value(record));
            }
            return;
        }
        if reply.by_tcp && !self.way.by_tcp && self.shows_comments {
            println!(";; Truncated, retrying in TCP mode.");
        }
        if self.shows_comments {
            println!(";; Got answer:");
            Self::head(answer);
            if answer.flags & 0x100 != 0 && answer.flags & 0x80 == 0 {
                println!(";; WARNING: recursion requested but not available");
            }
            println!();
        }
        self.sections(answer);
        if self.shows_stats {
            let kind = if reply.by_tcp { "TCP" } else { "UDP" };
            let now = dates::now();
            let time = dates::format(b"%a %b %d %H:%M:%S %Z %Y", now, &dates::parts(now, false));
            println!(
                ";; Query time: {} msec\n;; SERVER: {}({}) ({kind})\n;; WHEN: {}\n;; MSG SIZE  rcvd: {}\n",
                reply.time.as_millis(),
                place(server),
                self.server
                    .clone()
                    .unwrap_or_else(|| server.ip().to_string()),
                String::from_utf8_lossy(&time),
                answer.len()
            );
        }
    }

    /// Goes from the root to the servers that are responsible, as every server does.
    fn trace(&self) -> Result<u8, String> {
        let name = full(self.name.as_deref().unwrap_or("."));
        let start = Self {
            kind: 2,
            wants_recursion: true,
            ..self.clone()
        };
        let (mut server, mut reply) = start.ask(".", &self.servers()?)?;
        for _ in 0..32 {
            let answer = &reply.answer;
            let is_first = answer.questions.first().is_some_and(|it| it.0 == ".");
            let is_over = !is_first && !answer.parts[0].is_empty()
                || !answer.parts[1]
                    .iter()
                    .chain(&answer.parts[0])
                    .any(|it| it.kind == 2);
            let records = answer.parts[0].iter().chain(&answer.parts[1]);
            if !self.is_short {
                for record in records
                    .clone()
                    .filter(|it| self.wants_proofs || it.kind != 46)
                {
                    println!("{}", self.row(answer, record));
                }
                println!(
                    ";; Received {} bytes from {}({}) in {} ms\n",
                    answer.len(),
                    place(server),
                    server.ip(),
                    reply.time.as_millis()
                );
            } else if is_over {
                for record in &answer.parts[0] {
                    println!(
                        "{} {} from server {} in {} ms.",
                        dns::kind_name(record.kind),
                        answer.value(record),
                        server.ip(),
                        reply.time.as_millis()
                    );
                }
            }
            if is_over {
                return Ok(0);
            }
            let mut next = Vec::new();
            for record in records.filter(|it| it.kind == 2) {
                let host = answer.value(record);
                let known = answer.parts[2]
                    .iter()
                    .filter(|it| it.name.eq_ignore_ascii_case(&host) && matches!(it.kind, 1 | 28));
                let known: Vec<IpAddr> = known
                    .filter_map(|it| answer.value(it).parse().ok())
                    .collect();
                next.extend(known.iter().map(|it| SocketAddr::new(*it, 53)));
                if next.is_empty() && known.is_empty() {
                    let found = (host.trim_end_matches('.'), 53).to_socket_addrs();
                    next.extend(found.into_iter().flatten());
                }
                if next.len() >= 4 {
                    break;
                }
            }
            // Many networks have only IPv4.
            next.sort_by_key(|it| it.is_ipv6());
            next.retain(|it| self.only.is_none_or(|only| it.is_ipv4() == (only == 4)));
            let ask = Self {
                tries: 1,
                wants_recursion: false,
                ..self.clone()
            };
            (server, reply) = ask.ask(&name, &next)?;
        }
        Err("too many servers in a row".into())
    }
}

pub fn dig() -> Outcome {
    let words: Vec<String> = args::all()
        .iter()
        .map(|it| String::from_utf8_lossy(it).into_owned())
        .collect();
    let command = words.join(" ");
    let mut usual = Lookup::default();
    let mut lookups = Vec::new();
    let mut file = None;
    let mut waiting = words.into_iter();
    while let Some(word) = waiting.next() {
        if matches!(word.as_str(), "-h" | "--help" | "-help") {
            print!("{DIG_HELP}");
            return Ok(0);
        }
        if matches!(word.as_str(), "-v" | "--version") {
            println!("DiG (ristux) {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        let now: &mut Lookup = lookups.last_mut().unwrap_or(&mut usual);
        if let Some(server) = word.strip_prefix('@') {
            now.server = Some(server.to_owned());
            continue;
        }
        if let Some(setting) = word.strip_prefix('+') {
            if now.set(setting).is_none() {
                eprintln!("Invalid option: {word}\n{DIG_USAGE}");
                return Ok(1);
            }
            // This counts for everything, wherever it stands.
            usual.is_short = lookups.last().unwrap_or(&usual).is_short;
            continue;
        }
        if let Some(letter) = word.strip_prefix('-').and_then(|it| it.chars().next()) {
            if matches!(letter, '4' | '6') {
                usual.only = Some(if letter == '4' { 4 } else { 6 });
                for it in &mut lookups {
                    it.only = usual.only;
                }
                continue;
            }
            if matches!(letter, 'm' | 'u' | 'r' | 'i') {
                continue;
            }
            let value = word[1 + letter.len_utf8()..].to_owned();
            let value = if value.is_empty() {
                waiting.next()
            } else {
                Some(value)
            };
            let Some(value) = value else {
                eprintln!("Invalid option: {word}\n{DIG_USAGE}");
                return Ok(1);
            };
            let wrong = |what: &str| (1, format!("Invalid {what}: {value}"));
            match letter {
                'p' => now.port = value.parse().map_err(|_| wrong("port"))?,
                't' => now.kind = dns::kind(&value).ok_or_else(|| wrong("type"))?,
                'c' => now.class = dns::class(&value).ok_or_else(|| wrong("class"))?,
                'q' => lookups.push(Lookup {
                    name: Some(value),
                    ..usual.clone()
                }),
                'x' => {
                    let ip = value.parse::<IpAddr>();
                    let ip = ip.map_err(|_| (1, format!("Invalid IP address {value}")))?;
                    lookups.push(Lookup {
                        name: Some(dns::reversed(ip)),
                        kind: 12,
                        ..usual.clone()
                    });
                }
                'f' => file = Some(value),
                'b' | 'k' | 'y' => {}
                _ => {
                    eprintln!("Invalid option: {word}\n{DIG_USAGE}");
                    return Ok(1);
                }
            }
            continue;
        }
        if let Some(kind) = dns::kind(&word) {
            now.kind = kind;
        } else if let Some(class) = dns::class(&word) {
            now.class = class;
        } else {
            lookups.push(Lookup {
                name: Some(word),
                ..usual.clone()
            });
        }
    }
    if let Some(file) = file {
        let text = std::fs::read_to_string(&file).map_err(|err| {
            (
                8,
                format!(
                    "couldn't open specified batch file {file}: {}",
                    describe(&err)
                ),
            )
        })?;
        for line in text
            .lines()
            .filter(|it| !it.trim().is_empty() && !it.starts_with(['#', ';']))
        {
            let mut one = usual.clone();
            for word in line.split_whitespace() {
                if let Some(setting) = word.strip_prefix('+') {
                    let _ = one.set(setting);
                } else if let Some(server) = word.strip_prefix('@') {
                    one.server = Some(server.to_owned());
                } else if let Some(kind) = dns::kind(word) {
                    one.kind = kind;
                } else {
                    one.name = Some(word.to_owned());
                }
            }
            lookups.push(one);
        }
    }
    if lookups.is_empty() {
        // Without a name, the question is who the servers of the root are.
        lookups.push(Lookup {
            name: Some(".".into()),
            kind: 2,
            ..usual
        });
    }
    for it in &mut lookups {
        it.is_short = usual.is_short;
    }
    let mut status = 0;
    for (index, one) in lookups.iter().enumerate() {
        let servers = one.servers().map_err(|err| (1, err))?;
        let title = || {
            if index == 0 && one.shows_command && !one.is_short {
                println!(
                    "\n; <<>> DiG ristux-{} <<>> {command}",
                    env!("CARGO_PKG_VERSION")
                );
                if one.server.is_some() {
                    let count = servers.len();
                    println!(
                        "; ({count} server{} found)",
                        if count == 1 { "" } else { "s" }
                    );
                }
                println!(";; global options: +cmd");
            }
        };
        if one.is_trace {
            title();
            match one.trace() {
                Ok(_) => {}
                Err(message) => {
                    if !message.is_empty() {
                        println!(";; {message}");
                    }
                    println!(";; no servers could be reached");
                    status = 9;
                }
            }
            continue;
        }
        let names = one.names(one.name.as_deref().unwrap_or("."));
        for (number, name) in names.iter().enumerate() {
            match one.ask(name, &servers) {
                Ok((server, reply)) => {
                    // Other ends are tried if there is no such name.
                    if reply.answer.state() == 3 && number + 1 < names.len() {
                        continue;
                    }
                    title();
                    if one.shows_request && !one.is_short {
                        println!(";; Sending:");
                        let sent = one.question(name).encode(reply.answer.id);
                        if let Some(sent) = sent.ok().and_then(Answer::decode) {
                            Lookup::head(&sent);
                            println!();
                            one.sections(&sent);
                        }
                    }
                    one.show(server, &reply);
                }
                Err(message) if !message.is_empty() => return Err((10, message)),
                Err(_) => {
                    title();
                    println!(";; no servers could be reached");
                    status = 9;
                }
            }
            break;
        }
    }
    Ok(status)
}

const HOST_HELP: &str = "\
Usage: host [OPTION]... NAME|ADDRESS [SERVER]
Show the addresses of a name, or the name of an address.

  -t TYPE     something else about it: MX, NS, TXT, SOA, CNAME, ...
  -a          everything, the same as -v -t ANY
  -v, -d      show all that the server says
  -4, -6      reach the server only like this
  -T          with TCP
  -r          only what the server itself knows
  -p PORT     the port of the server
  -R N        how often to ask again
  -W SECONDS  how long to wait
  -w          wait without an end
  -s          accepted
";

/// What stands between a name and a value in the words of `host`.
fn phrase(kind: u16) -> String {
    match kind {
        1 => "has address".into(),
        28 => "has IPv6 address".into(),
        CNAME => "is an alias for".into(),
        15 => "mail is handled by".into(),
        2 => "name server".into(),
        12 => "domain name pointer".into(),
        16 => "descriptive text".into(),
        kind => format!("has {} record", dns::kind_name(kind)),
    }
}

fn without_dot(name: &str) -> &str {
    name.strip_suffix('.')
        .filter(|it| !it.is_empty())
        .unwrap_or(name)
}

pub fn host() -> Outcome {
    let known = args::Known {
        short: "aCdilrTvw46sVht:c:p:R:W:N:m:Ux:",
        long: &[("help", '\u{1}'), ("version", '\u{2}')],
        stops_early: false,
    };
    let Some(found) = crate::options(&known, "host", HOST_HELP)? else {
        return Ok(0);
    };
    if found.has('V') {
        println!("host (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let rest: Vec<String> = found
        .rest
        .iter()
        .map(|it| String::from_utf8_lossy(it).into_owned())
        .collect();
    let Some(name) = rest.first().filter(|_| rest.len() < 3) else {
        eprint!("{HOST_HELP}");
        return Ok(1);
    };
    let text = |letter| found.value(letter).map(String::from_utf8_lossy);
    let number = |letter| text(letter).and_then(|it| it.parse::<u32>().ok());
    let is_verbose = found.has('a') || found.has('v') || found.has('d');
    let mut lookup = Lookup {
        server: rest.get(1).cloned(),
        port: number('p').unwrap_or(53) as u16,
        only: if found.has('4') {
            Some(4)
        } else {
            found.has('6').then_some(6)
        },
        wants_recursion: !found.has('r'),
        wants_verified: false,
        size: None,
        uses_search: true,
        tries: number('R').unwrap_or(1).saturating_add(1),
        ..Lookup::default()
    };
    lookup.way.by_tcp = found.has('T');
    lookup.way.time = Duration::from_secs(number('W').map_or(5, |it| it.max(1)).into());
    if found.has('w') {
        lookup.way.time = Duration::from_secs(1 << 30);
    }
    let mut kinds = match text('t') {
        Some(it) => vec![dns::kind(&it).ok_or((2, format!("invalid type: {it}\n")))?],
        None if found.has('a') => vec![ANY],
        None => vec![1, 28, 15],
    };
    if let Some(class) = text('c') {
        lookup.class = dns::class(&class).ok_or((2, format!("invalid class: {class}\n")))?;
    }
    let servers = lookup.servers().map_err(|err| (1, err))?;
    let is_address = name.parse::<IpAddr>();
    let mut names = match is_address {
        Ok(ip) => {
            if !found.has('t') {
                kinds = vec![12];
            }
            vec![dns::reversed(ip)]
        }
        Err(_) => lookup.names(name),
    };
    let title = |server: SocketAddr| {
        if let Some(name) = &lookup.server {
            println!(
                "Using domain server:\nName: {name}\nAddress: {}\nAliases: \n",
                place(server)
            );
        }
    };
    let mut has_title = false;
    let mut index = 0;
    while let Some(kind) = kinds.get(index) {
        let ask = Lookup {
            kind: *kind,
            ..lookup.clone()
        };
        let one = names[0].clone();
        if is_verbose {
            println!("Trying \"{}\"", without_dot(&one));
        }
        let (server, reply) = match ask.ask(&one, &servers) {
            Ok(found) => found,
            Err(message) => {
                match message.is_empty() {
                    true => println!(";; no servers could be reached"),
                    false => println!("host: {message}"),
                }
                return Ok(1);
            }
        };
        let answer = &reply.answer;
        if answer.state() == 3 && names.len() > 1 {
            names.remove(0);
            continue;
        }
        if !std::mem::replace(&mut has_title, true) {
            title(server);
        }
        if answer.state() != 0 {
            // The address is meant here, and not its name at the server.
            let shown = if is_address.is_ok() {
                one
            } else {
                name.clone()
            };
            println!(
                "Host {shown} not found: {}({})",
                answer.state(),
                dns::state_name(answer.state())
            );
            return Ok(1);
        }
        if is_verbose {
            Lookup::head(answer);
            println!();
            lookup.sections(answer);
            let time = reply.time.as_millis();
            println!(
                "Received {} bytes from {} in {time} ms",
                answer.len(),
                place(server)
            );
            index += 1;
            continue;
        }
        if answer.parts[0].is_empty() && found.has('t') {
            println!(
                "{} has no {} record",
                without_dot(name),
                dns::kind_name(*kind)
            );
        }
        for record in &answer.parts[0] {
            // The alias was already shown with the first answer.
            if index > 0 && record.kind == CNAME && *kind != CNAME {
                continue;
            }
            let value = answer.value(record);
            println!(
                "{} {} {value}",
                without_dot(&record.name),
                phrase(record.kind)
            );
        }
        // Another name can have the rest.
        names.truncate(1);
        index += 1;
    }
    Ok(0)
}

const NSLOOKUP_HELP: &str = "\
Usage: nslookup [-OPTION]... [NAME|ADDRESS] [SERVER]
Show the addresses of a name, or the name of an address. Without NAME, read them and commands.

  -type=TYPE, -query=TYPE   something else about it: MX, NS, TXT, SOA, ...
  -port=PORT                the port of the server
  -timeout=SECONDS, -retry=N

Commands: NAME [SERVER], server SERVER, set OPTION, and exit.
";

struct Nslookup {
    lookup: Lookup,
    /// Whether only addresses are wanted, which are of two kinds.
    is_usual: bool,
    has_failed: bool,
}

impl Nslookup {
    fn set(&mut self, text: &str) {
        let (name, value) = text.split_once('=').unwrap_or((text, ""));
        let number = value.parse::<u32>().ok();
        match name {
            _ if name.starts_with("ty") || name.starts_with("q") => match dns::kind(value) {
                Some(kind) => {
                    self.lookup.kind = kind;
                    self.is_usual = false;
                }
                None => println!("unknown query type: {value}"),
            },
            _ if name.starts_with("cl") => match dns::class(value) {
                Some(class) => self.lookup.class = class,
                None => println!("unknown query class: {value}"),
            },
            _ if name.starts_with("po") => self.lookup.port = number.unwrap_or(53) as u16,
            _ if name.starts_with("ti") => {
                self.lookup.way.time = Duration::from_secs(number.unwrap_or(5).max(1).into());
            }
            _ if name.starts_with("ret") => self.lookup.tries = number.unwrap_or(3).max(1),
            "vc" => self.lookup.way.by_tcp = true,
            "novc" => self.lookup.way.by_tcp = false,
            "rec" | "recurse" => self.lookup.wants_recursion = true,
            "norec" | "norecurse" => self.lookup.wants_recursion = false,
            "sea" | "search" => self.lookup.uses_search = true,
            "nosea" | "nosearch" => self.lookup.uses_search = false,
            "deb" | "debug" | "nodeb" | "nodebug" | "d2" | "nod2" | "all" | "fail" | "nofail" => {}
            _ => println!("*** Invalid option: {text}"),
        }
    }

    fn find(&mut self, name: &str) -> Result<(), String> {
        let servers = self.lookup.servers()?;
        let ip = name.parse::<IpAddr>();
        let (kinds, names) = match ip {
            Ok(ip) => (vec![12], vec![dns::reversed(ip)]),
            Err(_) if self.is_usual => (vec![1, 28], self.lookup.names(name)),
            Err(_) => (vec![self.lookup.kind], self.lookup.names(name)),
        };
        let mut has_title = false;
        let mut has_answer = false;
        for (index, kind) in kinds.iter().enumerate() {
            let ask = Lookup {
                kind: *kind,
                ..self.lookup.clone()
            };
            let mut found = ask.ask(&names[0], &servers);
            for name in &names[1..] {
                if !found.as_ref().is_ok_and(|it| it.1.answer.state() == 3) {
                    break;
                }
                found = ask.ask(name, &servers);
            }
            let (server, reply) = match found {
                Ok(found) => found,
                Err(message) => {
                    self.has_failed = true;
                    match message.is_empty() {
                        true => println!(";; no servers could be reached\n"),
                        false => println!("nslookup: {message}"),
                    }
                    return Ok(());
                }
            };
            let answer = &reply.answer;
            if !has_title && ip.is_err() {
                let own = self.lookup.server.clone();
                let own = own.unwrap_or_else(|| server.ip().to_string());
                println!("Server:\t\t{own}\nAddress:\t{}\n", place(server));
            }
            if answer.state() != 0 {
                let name = if ip.is_ok() {
                    without_dot(&names[0])
                } else {
                    name
                };
                println!(
                    "** server can't find {name}: {}\n",
                    dns::state_name(answer.state())
                );
                self.has_failed = true;
                return Ok(());
            }
            if !has_title && ip.is_err() && answer.flags & 0x400 == 0 {
                println!("Non-authoritative answer:");
            }
            has_title = true;
            for record in &answer.parts[0] {
                if index > 0 && record.kind == CNAME {
                    continue;
                }
                has_answer = true;
                let owner = without_dot(&record.name);
                let value = answer.value(record);
                match record.kind {
                    1 | 28 => println!("Name:\t{owner}\nAddress: {value}"),
                    SOA => {
                        let words: Vec<&str> = value.split(' ').collect();
                        let titles = [
                            "origin",
                            "mail addr",
                            "serial",
                            "refresh",
                            "retry",
                            "expire",
                            "minimum",
                        ];
                        println!("{owner}");
                        for (title, word) in titles.iter().zip(words) {
                            println!("\t{title} = {}", without_dot(word));
                        }
                    }
                    CNAME => println!("{owner}\tcanonical name = {value}"),
                    12 => println!("{owner}\tname = {value}"),
                    15 => println!("{owner}\tmail exchanger = {value}"),
                    2 => println!("{owner}\tnameserver = {value}"),
                    16 => println!("{owner}\ttext = {value}"),
                    33 => println!("{owner}\tservice = {value}"),
                    kind => println!("{owner}\trdata_{kind} = {value}"),
                }
            }
        }
        if !has_answer {
            println!("*** Can't find {name}: No answer\n");
            return Ok(());
        }
        match kinds.iter().all(|it| matches!(it, 1 | 28)) {
            true => println!(),
            false => println!("\nAuthoritative answers can be found from:\n"),
        }
        Ok(())
    }
}

pub fn nslookup() -> Outcome {
    let lookup = Lookup {
        wants_verified: false,
        size: None,
        uses_search: true,
        ..Lookup::default()
    };
    let mut state = Nslookup {
        lookup,
        is_usual: true,
        has_failed: false,
    };
    let mut rest = Vec::new();
    for word in args::all() {
        let word = String::from_utf8_lossy(&word).into_owned();
        match word.strip_prefix('-').filter(|it| !it.is_empty()) {
            Some("h" | "-help" | "help" | "?") => {
                print!("{NSLOOKUP_HELP}");
                return Ok(0);
            }
            Some("version" | "-version") => {
                println!("nslookup (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            Some(option) => state.set(option),
            None => rest.push(word),
        }
    }
    state.lookup.server = rest.get(1).cloned();
    if let Some(name) = rest.first().filter(|it| *it != "-") {
        state.find(name).map_err(|err| (1, err))?;
        return Ok(state.has_failed.into());
    }
    let is_terminal = io::stdin().is_terminal();
    let mut lines = io::stdin().lock().lines();
    loop {
        if is_terminal {
            print!("> ");
            let _ = io::stdout().flush();
        }
        let Some(Ok(line)) = lines.next() else {
            return Ok(state.has_failed.into());
        };
        let words: Vec<&str> = line.split_whitespace().collect();
        match words[..] {
            [] => {}
            ["exit" | "quit", ..] => return Ok(state.has_failed.into()),
            ["help" | "?", ..] => print!("{NSLOOKUP_HELP}"),
            ["server" | "lserver", name] => {
                let old = state.lookup.server.replace(name.to_owned());
                match state.lookup.servers() {
                    Ok(servers) => {
                        println!("Default server: {name}");
                        for it in servers {
                            println!("Address: {}", place(it));
                        }
                    }
                    Err(message) => {
                        println!("nslookup: {message}");
                        state.lookup.server = old;
                    }
                }
            }
            ["set", ..] => words[1..].iter().for_each(|it| state.set(it)),
            [name, ref more @ ..] => {
                let old = state.lookup.server.clone();
                if let Some(server) = more.first() {
                    state.lookup.server = Some((*server).to_owned());
                }
                if let Err(message) = state.find(name) {
                    println!("nslookup: {message}");
                }
                state.lookup.server = old;
            }
        }
    }
}

/// The part of the name of this computer that says where it belongs. It says nothing without one.
pub fn domain() -> Outcome {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map_err(|err| (1, format!("the name of this computer: {}", describe(&err))))?;
    let name = name.trim();
    let hosts = std::fs::read_to_string("/etc/hosts").unwrap_or_default();
    let mut lines = hosts
        .lines()
        .map(|it| it.split('#').next().unwrap_or_default());
    // The first name in the line is the whole one.
    let full = lines.find_map(|line| {
        let names: Vec<&str> = line.split_whitespace().skip(1).collect();
        names.contains(&name).then(|| names[0].to_owned())
    });
    let full = full.unwrap_or_else(|| name.to_owned());
    if let Some((_, domain)) = full.split_once('.') {
        println!("{domain}");
    }
    Ok(0)
}
