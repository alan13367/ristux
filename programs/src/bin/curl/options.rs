//! The arguments.

use std::{
    collections::VecDeque,
    fs,
    io::{self, Read},
    net::IpAddr,
    time::Duration,
};

use ristux_programs::path;

use crate::{Failure, tls::Trust, url::escape};

pub const HELP: &str = "\
Usage: curl [OPTION]... URL...
Get what is at an address (http, https, or file), or send something there.

 Output
  -o, --output FILE        write to FILE
  -O, --remote-name        write to a file with the name that the address ends with
      --output-dir DIR     where these files are put; --create-dirs makes it
  -i, --include            also show the head of the answer
  -I, --head               only ask for the head
  -D, --dump-header FILE   write the head to FILE
  -s, --silent             no progress and no messages; -S shows messages again
  -v, --verbose            show what is sent and received
  -w, --write-out FORMAT   show facts at the end, such as '%{http_code}'
  -#, --progress-bar       show the progress as a line

 Request
  -L, --location           go on where the answer says; at most --max-redirs times
  -X, --request METHOD     use another method
  -H, --header LINE        send another field; `Name:` leaves one out
  -d, --data DATA          send DATA with POST; @FILE takes it from a file
      --data-raw, --data-binary, --data-urlencode, --json, --url-query
  -G, --get                put the data into the address
  -F, --form NAME=TEXT     send a form; @FILE sends a file
  -T, --upload-file FILE   send a file with PUT
  -u, --user NAME:PASSWORD  who you are; --oauth2-bearer TOKEN
  -b, --cookie TEXT|FILE   send cookies; -c, --cookie-jar FILE keeps them
  -A, --user-agent TEXT, -e, --referer TEXT, -r, --range RANGE
  -C, --continue-at PLACE  go on with a download; `-` finds the place itself
      --compressed         ask for a packed answer, and unpack it
  -z, --time-cond DATE|FILE  only what is newer

 Connection
  -f, --fail               fail for errors of the server; --fail-with-body
  -m, --max-time SECONDS, --connect-timeout SECONDS
      --retry NUM, --retry-delay SECONDS, --retry-all-errors, --retry-connrefused
  -k, --insecure           do not check who the server is
      --cacert FILE, -E, --cert FILE, --key FILE
      --resolve HOST:PORT:ADDRESS, --unix-socket FILE, -4, -6
";

#[derive(Default)]
pub struct Options {
    pub urls: Vec<String>,
    /// Where the answers go; `None` means the name in the address.
    pub outputs: VecDeque<Option<String>>,
    pub all_remote_names: bool,
    pub output_dir: Option<String>,
    pub makes_dirs: bool,
    pub shows_head: bool,
    pub only_head: bool,
    pub head_file: Option<String>,
    pub is_silent: bool,
    pub shows_errors: bool,
    pub is_verbose: bool,
    pub write_out: Option<String>,
    pub has_bar: bool,
    pub hides_progress: bool,
    pub follows: bool,
    pub trusts_location: bool,
    pub max_redirects: Option<u64>,
    pub keeps_method: Vec<u16>,
    pub method: Option<String>,
    pub fields: Vec<String>,
    pub data: Option<Vec<u8>>,
    pub is_json: bool,
    pub is_get: bool,
    pub query: Vec<String>,
    /// `NAME=TEXT`, and whether `@` and `;` mean nothing in it.
    pub form: Vec<(String, bool)>,
    pub upload: Option<String>,
    pub user: Option<(String, String)>,
    pub bearer: Option<String>,
    pub cookies: Vec<String>,
    pub cookie_jar: Option<String>,
    pub agent: Option<String>,
    pub referer: Option<String>,
    pub range: Option<String>,
    pub start: Option<String>,
    pub is_packed: bool,
    pub since: Option<String>,
    pub keeps_time: bool,
    pub fails: bool,
    pub fails_with_body: bool,
    pub max_time: Option<Duration>,
    pub connect_time: Option<Duration>,
    pub retries: u32,
    pub retry_delay: Option<Duration>,
    pub retries_all: bool,
    pub retries_refused: bool,
    pub max_size: Option<u64>,
    pub is_early: bool,
    pub keeps_dots: bool,
    pub is_http10: bool,
    pub trust: Trust,
    pub resolve: Vec<(String, u16, Vec<IpAddr>)>,
    pub unix_socket: Option<String>,
    pub only_ip: Option<u8>,
    pub wants_help: bool,
    pub wants_version: bool,
}

const SHORT: &[(char, &str)] = &[
    ('o', "output"),
    ('O', "remote-name"),
    ('i', "include"),
    ('I', "head"),
    ('D', "dump-header"),
    ('s', "silent"),
    ('S', "show-error"),
    ('v', "verbose"),
    ('w', "write-out"),
    ('#', "progress-bar"),
    ('L', "location"),
    ('X', "request"),
    ('H', "header"),
    ('d', "data"),
    ('G', "get"),
    ('F', "form"),
    ('T', "upload-file"),
    ('u', "user"),
    ('b', "cookie"),
    ('c', "cookie-jar"),
    ('A', "user-agent"),
    ('e', "referer"),
    ('r', "range"),
    ('C', "continue-at"),
    ('z', "time-cond"),
    ('R', "remote-time"),
    ('f', "fail"),
    ('m', "max-time"),
    ('k', "insecure"),
    ('E', "cert"),
    ('4', "ipv4"),
    ('6', "ipv6"),
    ('0', "http1.0"),
    ('N', "no-buffer"),
    ('g', "globoff"),
    ('n', "netrc"),
    ('q', "disable"),
    ('j', "junk-session-cookies"),
    ('J', "remote-header-name"),
    ('K', "config"),
    ('h', "help"),
    ('V', "version"),
    ('Z', "parallel"),
];

/// Options that do nothing here, because it is always done so or does not matter.
const IGNORED: &[&str] = &[
    "no-buffer",
    "globoff",
    "netrc",
    "disable",
    "junk-session-cookies",
    "parallel",
    "http1.1",
    "http2",
    "http3",
    "http2-prior-knowledge",
    "tcp-nodelay",
    "tcp-fastopen",
    "keepalive",
    "tlsv1",
    "tlsv1.2",
    "tlsv1.3",
    "tlsv1.0",
    "tlsv1.1",
    "ssl-reqd",
    "basic",
    "styled-output",
    "sessionid",
    "alpn",
    "netrc-optional",
    "remote-header-name",
    "ssl-no-revoke",
    "parallel-immediate",
    "clobber",
    "disallow-username-in-url",
    "buffer",
];

const WITH_VALUE: &[&str] = &[
    "output",
    "output-dir",
    "dump-header",
    "write-out",
    "request",
    "header",
    "data",
    "data-ascii",
    "data-raw",
    "data-binary",
    "data-urlencode",
    "json",
    "url-query",
    "form",
    "form-string",
    "upload-file",
    "user",
    "oauth2-bearer",
    "cookie",
    "cookie-jar",
    "user-agent",
    "referer",
    "range",
    "continue-at",
    "time-cond",
    "max-time",
    "connect-timeout",
    "retry",
    "retry-delay",
    "retry-max-time",
    "cacert",
    "cert",
    "key",
    "resolve",
    "unix-socket",
    "max-redirs",
    "url",
    "max-filesize",
    "config",
    "proto",
    "proto-redir",
    "proto-default",
    "ciphers",
    "keepalive-time",
    "limit-rate",
    "expect100-timeout",
    "speed-limit",
    "speed-time",
    "tls-max",
    "interface",
    "parallel-max",
    "noproxy",
    "capath",
];

const FLAGS: &[&str] = &[
    "remote-name",
    "remote-name-all",
    "create-dirs",
    "include",
    "show-headers",
    "head",
    "silent",
    "show-error",
    "verbose",
    "progress-bar",
    "progress-meter",
    "location",
    "location-trusted",
    "post301",
    "post302",
    "post303",
    "get",
    "compressed",
    "remote-time",
    "fail",
    "fail-with-body",
    "fail-early",
    "retry-all-errors",
    "retry-connrefused",
    "insecure",
    "ipv4",
    "ipv6",
    "http1.0",
    "path-as-is",
    "help",
    "version",
];

fn usage(message: String) -> Failure {
    Failure::new(2, message)
}

fn seconds(name: &str, value: &str) -> Result<Duration, Failure> {
    let bad = || {
        usage(format!(
            "option {name}: expected a proper numerical parameter"
        ))
    };
    let number: f64 = value.parse().map_err(|_| bad())?;
    Duration::try_from_secs_f64(number).map_err(|_| bad())
}

/// Reads a file for `@name`, or the standard input for `@-`.
fn content(name: &str, option: &str) -> Result<Vec<u8>, Failure> {
    let mut data = Vec::new();
    let result = match name {
        "-" => io::stdin().read_to_end(&mut data).map(|_| data),
        name => fs::read(path(name.as_bytes())),
    };
    result.map_err(|_| {
        Failure::new(
            26,
            format!("option {option}: error encountered when reading a file"),
        )
    })
}

impl Options {
    pub fn parse(args: Vec<String>) -> Result<Self, Failure> {
        let mut options = Self::default();
        options.read(args)?;
        Ok(options)
    }

    fn read(&mut self, args: Vec<String>) -> Result<(), Failure> {
        let mut args = args.into_iter();
        let mut only_urls = false;
        while let Some(arg) = args.next() {
            if only_urls || !arg.starts_with('-') || arg == "-" {
                self.urls.push(arg);
            } else if arg == "--" {
                only_urls = true;
            } else if let Some(name) = arg.strip_prefix("--") {
                let (name, is_on) = self
                    .find(name)
                    .ok_or_else(|| usage(format!("option {arg}: is unknown")))?;
                let value = match WITH_VALUE.contains(&name) {
                    true => args
                        .next()
                        .ok_or_else(|| usage(format!("option {arg}: requires parameter")))?,
                    false => String::new(),
                };
                self.set(name, &arg, value, is_on)?;
            } else {
                let mut letters = arg[1..].char_indices();
                while let Some((at, letter)) = letters.next() {
                    let shown = format!("-{letter}");
                    let found = SHORT.iter().find(|(short, _)| *short == letter);
                    let (_, name) =
                        found.ok_or_else(|| usage(format!("option {arg}: is unknown")))?;
                    if !WITH_VALUE.contains(name) {
                        self.set(name, &shown, String::new(), true)?;
                        continue;
                    }
                    let rest = &arg[1 + at + letter.len_utf8()..];
                    let value = match rest {
                        "" => args
                            .next()
                            .ok_or_else(|| usage(format!("option {shown}: requires parameter")))?,
                        rest => rest.to_owned(),
                    };
                    self.set(name, &shown, value, true)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// The whole name of an option, and whether it turns something on.
    fn find(&self, name: &str) -> Option<(&'static str, bool)> {
        let all = || WITH_VALUE.iter().chain(FLAGS).chain(IGNORED).copied();
        if let Some(found) = all().find(|known| *known == name) {
            return Some((found, true));
        }
        if let Some(name) = name.strip_prefix("no-") {
            return FLAGS
                .iter()
                .chain(IGNORED)
                .copied()
                .find(|known| *known == name)
                .map(|found| (found, false));
        }
        // The start is enough when there is only one such option.
        let mut found = all().filter(|known| known.starts_with(name));
        found
            .next()
            .filter(|_| found.next().is_none())
            .map(|found| (found, true))
    }

    fn add_data(&mut self, data: Vec<u8>) {
        match &mut self.data {
            None => self.data = Some(data),
            Some(old) if self.is_json => old.extend(data),
            Some(old) => {
                old.push(b'&');
                old.extend(data);
            }
        }
    }

    fn set(
        &mut self,
        name: &'static str,
        shown: &str,
        value: String,
        is_on: bool,
    ) -> Result<(), Failure> {
        let number = |text: &str| {
            text.parse::<u64>().map_err(|_| {
                usage(format!(
                    "option {shown}: expected a proper numerical parameter"
                ))
            })
        };
        match name {
            "url" => self.urls.push(value),
            "output" => self.outputs.push_back(Some(value)),
            "remote-name" => self.outputs.push_back(None),
            "remote-name-all" => self.all_remote_names = is_on,
            "output-dir" => self.output_dir = Some(value),
            "create-dirs" => self.makes_dirs = is_on,
            "include" | "show-headers" => self.shows_head = is_on,
            "head" => self.only_head = is_on,
            "dump-header" => self.head_file = Some(value),
            "silent" => self.is_silent = is_on,
            "show-error" => self.shows_errors = is_on,
            "verbose" => self.is_verbose = is_on,
            "write-out" => {
                self.write_out = Some(match value.strip_prefix('@') {
                    Some(file) => String::from_utf8_lossy(&content(file, shown)?).into_owned(),
                    None => value,
                });
            }
            "progress-bar" => self.has_bar = is_on,
            "progress-meter" => self.hides_progress = !is_on,
            "location" => self.follows = is_on,
            "location-trusted" => (self.follows, self.trusts_location) = (is_on, is_on),
            "max-redirs" => {
                self.max_redirects = Some(if value == "-1" {
                    u64::MAX
                } else {
                    number(&value)?
                })
            }
            "post301" => self.keeps_method.push(301),
            "post302" => self.keeps_method.push(302),
            "post303" => self.keeps_method.push(303),
            "request" => self.method = Some(value),
            "header" => match value.strip_prefix('@') {
                Some(file) => {
                    let text = String::from_utf8_lossy(&content(file, shown)?).into_owned();
                    self.fields.extend(
                        text.lines()
                            .filter(|line| !line.is_empty())
                            .map(str::to_owned),
                    );
                }
                None => self.fields.push(value),
            },
            "data" | "data-ascii" => {
                let data = match value.strip_prefix('@') {
                    Some(file) => {
                        let mut data = content(file, shown)?;
                        data.retain(|byte| !matches!(byte, b'\r' | b'\n' | 0));
                        data
                    }
                    None => value.into_bytes(),
                };
                self.add_data(data);
            }
            "data-raw" => self.add_data(value.into_bytes()),
            "data-binary" | "json" => {
                self.is_json |= name == "json";
                let data = match value.strip_prefix('@') {
                    Some(file) => content(file, shown)?,
                    None => value.into_bytes(),
                };
                self.add_data(data);
            }
            "data-urlencode" => {
                let text = encoded(&value, shown)?;
                self.add_data(text.into_bytes());
            }
            "url-query" => {
                let text = match value.strip_prefix('+') {
                    Some(text) => text.to_owned(),
                    None => encoded(&value, shown)?,
                };
                self.query.push(text);
            }
            "get" => self.is_get = is_on,
            "form" | "form-string" => {
                if !value.contains('=') {
                    return Err(usage(format!("option {shown}: is badly used here")));
                }
                self.form.push((value, name == "form-string"));
            }
            "upload-file" => self.upload = Some(value),
            "user" => {
                let (user, password) = value.split_once(':').unwrap_or((&value, ""));
                self.user = Some((user.to_owned(), password.to_owned()));
            }
            "oauth2-bearer" => self.bearer = Some(value),
            "cookie" => self.cookies.push(value),
            "cookie-jar" => self.cookie_jar = Some(value),
            "user-agent" => self.agent = Some(value),
            "referer" => self.referer = Some(value),
            "range" => self.range = Some(value),
            "continue-at" => self.start = Some(value),
            "compressed" => self.is_packed = is_on,
            "time-cond" => self.since = Some(value),
            "remote-time" => self.keeps_time = is_on,
            "fail" => self.fails = is_on,
            "fail-with-body" => self.fails_with_body = is_on,
            "fail-early" => self.is_early = is_on,
            "max-time" => {
                self.max_time = Some(seconds(shown, &value)?).filter(|time| !time.is_zero())
            }
            "connect-timeout" => {
                self.connect_time = Some(seconds(shown, &value)?).filter(|time| !time.is_zero())
            }
            "retry" => self.retries = number(&value)?.min(u64::from(u32::MAX)) as u32,
            "retry-delay" => self.retry_delay = Some(seconds(shown, &value)?),
            "retry-all-errors" => self.retries_all = is_on,
            "retry-connrefused" => self.retries_refused = is_on,
            "max-filesize" => self.max_size = Some(number(&value)?),
            "insecure" => self.trust.accepts_all = is_on,
            "cacert" => self.trust.authorities = Some(value),
            "cert" => {
                let key = self
                    .trust
                    .certificate
                    .take()
                    .map_or_else(|| value.clone(), |(_, key)| key);
                self.trust.certificate = Some((value, key));
            }
            "key" => {
                let certificate = self
                    .trust
                    .certificate
                    .take()
                    .map_or_else(|| value.clone(), |(file, _)| file);
                self.trust.certificate = Some((certificate, value));
            }
            "resolve" => {
                let mut parts = value.trim_start_matches('+').splitn(3, ':');
                let found = (|| {
                    let (host, port, addresses) =
                        (parts.next()?, parts.next()?.parse().ok()?, parts.next()?);
                    let address = |text: &str| text.trim_matches(['[', ']']).parse().ok();
                    let addresses = addresses
                        .split(',')
                        .map(address)
                        .collect::<Option<Vec<_>>>()?;
                    Some((host.to_owned(), port, addresses))
                })();
                self.resolve.push(found.ok_or_else(|| {
                    Failure::new(
                        49,
                        format!("Couldn't parse CURLOPT_RESOLVE entry '{value}'"),
                    )
                })?);
            }
            "unix-socket" => self.unix_socket = Some(value),
            "ipv4" => self.only_ip = Some(4),
            "ipv6" => self.only_ip = Some(6),
            "http1.0" => self.is_http10 = is_on,
            "path-as-is" => self.keeps_dots = is_on,
            "config" => {
                let text = String::from_utf8_lossy(&content(&value, shown)?).into_owned();
                self.read(config(&text))?;
            }
            "help" => self.wants_help = true,
            "version" => self.wants_version = true,
            // Encryption that is not older is what these ask for.
            _ => {}
        }
        Ok(())
    }
}

/// Reads `name=text`, `=text`, `text`, `name@file`, or `@file` for an address.
fn encoded(value: &str, shown: &str) -> Result<String, Failure> {
    let (name, data) = match value.find(['=', '@']) {
        None => ("", value.as_bytes().to_vec()),
        Some(at) => {
            let (name, rest) = value.split_at(at);
            let data = match rest.strip_prefix('@') {
                Some(file) => content(file, shown)?,
                None => rest.as_bytes()[1..].to_vec(),
            };
            (name, data)
        }
    };
    let data = escape(&data).replace("%20", "+");
    Ok(if name.is_empty() {
        data
    } else {
        format!("{name}={data}")
    })
}

/// The arguments in a file: `name = "value"`, one in each line.
fn config(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let end = line.find([' ', '\t', '=', ':']).unwrap_or(line.len());
        let (name, rest) = line.split_at(end);
        args.push(if name.starts_with('-') {
            name.to_owned()
        } else {
            format!("--{name}")
        });
        let rest = rest.trim_start_matches([' ', '\t', '=', ':']);
        if let Some(rest) = rest.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = rest.chars();
            while let Some(char) = chars.next().filter(|char| *char != '"') {
                value.push(match char {
                    '\\' => match chars.next() {
                        Some('n') => '\n',
                        Some('t') => '\t',
                        Some('r') => '\r',
                        Some(other) => other,
                        None => '\\',
                    },
                    char => char,
                });
            }
            args.push(value);
        } else if !rest.is_empty() {
            args.push(rest.to_owned());
        }
    }
    args
}

/// The file name at the end of an address, as it is written there.
pub fn remote_name(path: &str) -> String {
    let path = path.split('?').next().unwrap_or_default();
    match path.trim_end_matches('/').rsplit('/').next() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => String::from("curl_response"),
    }
}
