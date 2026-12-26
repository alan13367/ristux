//! `envsubst` and `locale`.

use std::{
    collections::HashSet,
    env,
    io::{self, Read, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
};

use ristux_programs::{args::Known, describe};

use crate::{Outcome, options, shown};

const ENVSUBST_HELP: &str = "\
Usage: envsubst [OPTION] [TEXT]
Copy the standard input, with the values of variables in the place of $NAME and ${NAME}. With TEXT,
only those that TEXT has, such as '$HOME ${USER}'.

  -v, --variables  show the names of the variables in TEXT
";

const ENVSUBST: Known = Known {
    short: "vhV",
    long: &[("variables", 'v'), ("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

/// Goes through a text. `take` gets what is between variables, and then a name with how it stands
/// in the text.
fn variables<'a>(text: &'a [u8], mut take: impl FnMut(&'a [u8], Option<(&'a [u8], &'a [u8])>)) {
    let (mut at, mut done) = (0, 0);
    while at < text.len() {
        if text[at] != b'$' {
            at += 1;
            continue;
        }
        let has_brace = text.get(at + 1) == Some(&b'{');
        let start = at + 1 + usize::from(has_brace);
        let is_part = |it: &&u8| it.is_ascii_alphanumeric() || **it == b'_';
        let len = text[start.min(text.len())..]
            .iter()
            .take_while(is_part)
            .count();
        let end = start + len;
        if len == 0 || text[start].is_ascii_digit() || (has_brace && text.get(end) != Some(&b'}')) {
            at += 1;
            continue;
        }
        let after = end + usize::from(has_brace);
        take(&text[done..at], Some((&text[start..end], &text[at..after])));
        (at, done) = (after, after);
    }
    take(&text[done..], None);
}

pub fn envsubst() -> Outcome {
    let Some(found) = options(&ENVSUBST, "envsubst", ENVSUBST_HELP)? else {
        return Ok(0);
    };
    let wanted = match found.rest.as_slice() {
        [] if found.has('v') => return Err((1, "missing arguments".into())),
        [] => None,
        [text] => Some(text),
        _ => return Err((1, "too many arguments".into())),
    };
    let mut out = io::stdout().lock();
    let mut names = HashSet::new();
    if let Some(text) = wanted {
        variables(text, |_, name| {
            if let Some((name, _)) = name {
                if found.has('v') {
                    let _ = writeln!(out, "{}", shown(name));
                }
                names.insert(name);
            }
        });
    }
    if found.has('v') {
        return Ok(0);
    }
    let mut text = Vec::new();
    let read = io::stdin().read_to_end(&mut text);
    read.map_err(|err| {
        (
            1,
            format!("error while reading standard input: {}", describe(&err)),
        )
    })?;
    let mut result = Vec::with_capacity(text.len());
    variables(&text, |before, name| {
        result.extend_from_slice(before);
        match name {
            Some((name, _)) if wanted.is_none() || names.contains(name) => {
                let value = env::var_os(std::ffi::OsStr::from_bytes(name));
                result.extend(value.unwrap_or_default().into_vec());
            }
            Some((_, text)) => result.extend_from_slice(text),
            None => {}
        }
    });
    let written = out.write_all(&result);
    written.map_err(|err| (1, format!("write error: {}", describe(&err))))?;
    Ok(0)
}

const LOCALE_HELP: &str = "\
Usage: locale [OPTION]... [NAME]...
Show how programs write numbers, dates, and texts. Commands on Ristux always do it as in the
locale C, with letters in UTF-8.

  -a, --all-locales    show all locales
  -m, --charmaps       show the encodings
  -c, --category-name  show the name of the category, too
  -k, --keyword-name   show the names of what is asked for, too
";

const LOCALE: Known = Known {
    short: "amckhV",
    long: &[
        ("all-locales", 'a'),
        ("charmaps", 'm'),
        ("category-name", 'c'),
        ("keyword-name", 'k'),
        ("verbose", 'v'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const CATEGORIES: [&str; 12] = [
    "LC_CTYPE",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_COLLATE",
    "LC_MONETARY",
    "LC_MESSAGES",
    "LC_PAPER",
    "LC_NAME",
    "LC_ADDRESS",
    "LC_TELEPHONE",
    "LC_MEASUREMENT",
    "LC_IDENTIFICATION",
];

/// Keywords with their category. Numbers have no quotes.
const KEYWORDS: &[(&str, &str, &str)] = &[
    ("LC_CTYPE", "charmap", "\"UTF-8\""),
    ("LC_NUMERIC", "decimal_point", "\".\""),
    ("LC_NUMERIC", "thousands_sep", "\"\""),
    ("LC_NUMERIC", "grouping", "-1"),
    ("LC_TIME", "abday", "\"Sun;Mon;Tue;Wed;Thu;Fri;Sat\""),
    (
        "LC_TIME",
        "day",
        "\"Sunday;Monday;Tuesday;Wednesday;Thursday;Friday;Saturday\"",
    ),
    (
        "LC_TIME",
        "abmon",
        "\"Jan;Feb;Mar;Apr;May;Jun;Jul;Aug;Sep;Oct;Nov;Dec\"",
    ),
    (
        "LC_TIME",
        "mon",
        "\"January;February;March;April;May;June;July;August;September;October;November;December\"",
    ),
    ("LC_TIME", "am_pm", "\"AM;PM\""),
    ("LC_TIME", "d_t_fmt", "\"%a %b %e %H:%M:%S %Y\""),
    ("LC_TIME", "d_fmt", "\"%m/%d/%y\""),
    ("LC_TIME", "t_fmt", "\"%H:%M:%S\""),
    ("LC_TIME", "t_fmt_ampm", "\"%I:%M:%S %p\""),
    ("LC_TIME", "first_weekday", "1"),
    ("LC_MESSAGES", "yesexpr", "\"^[yY]\""),
    ("LC_MESSAGES", "noexpr", "\"^[nN]\""),
    ("LC_PAPER", "height", "297"),
    ("LC_PAPER", "width", "210"),
    ("LC_MEASUREMENT", "measurement", "1"),
];

pub fn locale() -> Outcome {
    let Some(found) = options(&LOCALE, "locale", LOCALE_HELP)? else {
        return Ok(0);
    };
    if found.has('a') {
        println!("C\nC.utf8\nPOSIX");
        return Ok(0);
    }
    if found.has('m') {
        println!("UTF-8");
        return Ok(0);
    }
    let value = |name: &str| env::var(name).ok().filter(|it| !it.is_empty());
    if found.rest.is_empty() {
        let (all, lang) = (value("LC_ALL"), value("LANG"));
        println!("LANG={}", lang.as_deref().unwrap_or_default());
        println!("LANGUAGE={}", value("LANGUAGE").unwrap_or_default());
        for name in CATEGORIES {
            // Quotes tell that it was not set itself.
            match value(name).filter(|_| all.is_none()) {
                Some(own) => println!("{name}={own}"),
                None => {
                    let other = all.as_deref().or(lang.as_deref());
                    println!("{name}=\"{}\"", other.unwrap_or("POSIX"));
                }
            }
        }
        println!("LC_ALL={}", all.unwrap_or_default());
        return Ok(0);
    }
    let mut status = 0;
    for name in found.rest.iter().map(|it| shown(it)) {
        let is_category = CATEGORIES.contains(&&*name);
        let wanted = KEYWORDS.iter().filter(|it| {
            if is_category {
                it.0 == name
            } else {
                it.1 == name
            }
        });
        let wanted: Vec<_> = wanted.collect();
        if wanted.is_empty() && !is_category {
            eprintln!("locale: unknown name \"{name}\"");
            status = 1;
        }
        if found.has('c')
            && let Some((category, ..)) = wanted.first()
        {
            println!("{category}");
        }
        for (_, keyword, value) in wanted {
            match found.has('k') {
                true => println!("{keyword}={value}"),
                false => println!("{}", value.trim_matches('"')),
            }
        }
    }
    Ok(status)
}
