//! Sorts the arguments of a script, so that it can go through them one after the other.

use ristux_programs::args::{self, Known};

use crate::{Outcome, options, shown};

const HELP: &str = "\
Usage: getopt OPTSTRING PARAMETERS
       getopt [OPTION]... -o OPTSTRING [--] PARAMETERS
Print PARAMETERS in an order that a script can use: options first, then `--`.

  -o, --options=OPTSTRING   short options; `:` after one asks for a value, and `::`
                            allows one
  -l, --longoptions=NAMES   long options with commas between them, and the same colons
  -a, --alternative         long options can begin with a single dash
  -n, --name=NAME           the name that errors begin with
  -q, --quiet               no messages about wrong options
  -Q, --quiet-output        print nothing but errors
  -s, --shell=SHELL         quote for sh, bash, csh, or tcsh
  -T, --test                exit with status 4, which tells this version apart
  -u, --unquoted            do not quote
";

const KNOWN: Known = Known {
    short: "+ao:l:n:qQs:TuhV",
    long: &[
        ("options=", 'o'),
        ("longoptions=", 'l'),
        ("alternative", 'a'),
        ("name=", 'n'),
        ("quiet", 'q'),
        ("quiet-output", 'Q'),
        ("shell=", 's'),
        ("test", 'T'),
        ("unquoted", 'u'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

/// How many colons follow after an option.
#[derive(Clone, Copy, PartialEq)]
enum Value {
    Never,
    Always,
    Maybe,
}

fn value_of(colons: usize) -> Value {
    match colons {
        0 => Value::Never,
        1 => Value::Always,
        _ => Value::Maybe,
    }
}

pub fn run() -> Outcome {
    let all = args::all();
    // The old form has the options first, and does not quote.
    let is_old = all.first().is_some_and(|first| !first.starts_with(b"-"));
    let (mut short, mut long) = (String::new(), Vec::new());
    let (mut name, mut has_short) = (String::from("getopt"), false);
    let (mut is_quiet, mut is_silent, mut quotes) = (false, false, !is_old);
    let mut is_alternative = false;
    let mut rest;
    if is_old {
        short = shown(&all[0]);
        rest = all[1..].to_vec();
        if rest.first().is_some_and(|first| first == b"--") {
            rest.remove(0);
        }
    } else {
        let Some(found) = options(&KNOWN, "getopt", HELP).map_err(|(_, err)| (2, err))? else {
            return Ok(0);
        };
        for (letter, value) in found.options {
            let text = shown(&value.unwrap_or_default());
            match letter {
                'o' => (short, has_short) = (text, true),
                'l' => long.extend(text.split([',', ' ']).filter(|name| !name.is_empty()).map(
                    |name| {
                        let end = name.trim_end_matches(':');
                        (end.to_owned(), value_of(name.len() - end.len()))
                    },
                )),
                'a' => is_alternative = true,
                'n' => name = text,
                'q' => is_quiet = true,
                'Q' => is_silent = true,
                'T' => return Ok(4),
                'u' => quotes = false,
                _ => {}
            }
        }
        rest = found.rest;
        if !has_short {
            if rest.is_empty() {
                return Err((
                    2,
                    String::from(
                        "missing optstring argument\nTry 'getopt --help' for more information.",
                    ),
                ));
            }
            short = shown(&rest.remove(0));
        }
    }
    let stops_early = short.starts_with('+') || std::env::var_os("POSIXLY_CORRECT").is_some();
    let keeps_order = short.starts_with('-');
    let short = short.trim_start_matches(['+', '-']).to_owned();
    let short_value = |letter: char| {
        let at = short.find(letter).filter(|_| letter != ':')?;
        let after = &short[at + letter.len_utf8()..];
        Some(value_of(after.len() - after.trim_start_matches(':').len()))
    };
    let quote = |text: &str| match quotes {
        true => format!("'{}'", text.replace('\'', "'\\''")),
        false => text.to_owned(),
    };
    let mut is_wrong = false;
    let mut complain = |message: String| {
        is_wrong = true;
        if !is_quiet {
            eprintln!("{name}: {message}");
        }
    };
    let (mut line, mut others) = (String::new(), Vec::new());
    let mut words = rest.iter().map(|word| shown(word));
    while let Some(word) = words.next() {
        if word == "--" {
            others.extend(words.by_ref());
            break;
        }
        let is_long = word.starts_with("--")
            || is_alternative
                && word.len() > 2
                && word.starts_with('-')
                && long.iter().any(|(name, _)| {
                    let wanted = word[1..].split('=').next().unwrap_or_default();
                    name.starts_with(wanted)
                });
        if is_long {
            let text = word.trim_start_matches('-');
            let (wanted, value) = match text.split_once('=') {
                Some((wanted, value)) => (wanted, Some(value.to_owned())),
                None => (text, None),
            };
            let exact = long.iter().find(|(name, _)| name == wanted);
            let mut near = long.iter().filter(|(name, _)| name.starts_with(wanted));
            let found = match (exact, near.next(), near.next()) {
                (Some(exact), ..) => exact,
                (None, Some(only), None) => only,
                (None, None, _) => {
                    complain(format!("unrecognized option '--{wanted}'"));
                    continue;
                }
                _ => {
                    let names: Vec<String> = long
                        .iter()
                        .filter(|(name, _)| name.starts_with(wanted))
                        .map(|(name, _)| format!(" '--{name}'"))
                        .collect();
                    complain(format!(
                        "option '--{wanted}' is ambiguous; possibilities:{}",
                        names.concat()
                    ));
                    continue;
                }
            };
            let value = match (found.1, value) {
                (Value::Never, Some(_)) => {
                    complain(format!("option '--{}' doesn't allow an argument", found.0));
                    continue;
                }
                (Value::Never, None) => None,
                (Value::Maybe, value) => Some(value.unwrap_or_default()),
                (Value::Always, Some(value)) => Some(value),
                (Value::Always, None) => match words.next() {
                    Some(value) => Some(value),
                    None => {
                        complain(format!("option '--{}' requires an argument", found.0));
                        continue;
                    }
                },
            };
            line += &format!(" --{}", found.0);
            if let Some(value) = value {
                line += &format!(" {}", quote(&value));
            }
        } else if word.len() > 1 && word.starts_with('-') {
            let mut letters = word[1..].char_indices();
            while let Some((at, letter)) = letters.next() {
                let Some(kind) = short_value(letter) else {
                    complain(format!("invalid option -- '{letter}'"));
                    continue;
                };
                let after = word[1 + at + letter.len_utf8()..].to_owned();
                let value = match kind {
                    Value::Never => {
                        line += &format!(" -{letter}");
                        continue;
                    }
                    Value::Maybe => after,
                    Value::Always if !after.is_empty() => after,
                    Value::Always => match words.next() {
                        Some(value) => value,
                        None => {
                            complain(format!("option requires an argument -- '{letter}'"));
                            break;
                        }
                    },
                };
                line += &format!(" -{letter} {}", quote(&value));
                break;
            }
        } else if keeps_order {
            line += &format!(" {}", quote(&word));
        } else {
            others.push(word);
            if stops_early {
                others.extend(words.by_ref());
            }
        }
    }
    if !is_silent {
        line += " --";
        for other in others {
            line += &format!(" {}", quote(&other));
        }
        println!("{line}");
    }
    Ok(u8::from(is_wrong))
}
