//! Manages the models that programs can use, and is the service that passes requests on to them.

mod config;
mod engine;
mod meter;
mod service;

use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    process::ExitCode,
};

use config::Count;
use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
    models::{DEFAULT, ask},
    path,
    terminal::Keys,
};
use serde_json::{Value, json};

const KNOWN: Known = Known {
    short: "m:a:c:k:njh",
    long: &[
        ("model=", 'm'),
        ("api=", 'a'),
        ("context=", 'c'),
        ("key-file=", 'k'),
        ("no-key", 'n'),
        ("json", 'j'),
        ("help", 'h'),
    ],
    stops_early: false,
};

const HELP: &str = "\
Usage: models [--json]
       models ask [--model=MODEL] [TEXT]...
       models usage [--json]
       models add [--api=openai|anthropic] [--key-file=FILE|--no-key] NAME ADDRESS [MODEL]...
       models add [--context=TOKENS] NAME FILE.gguf
       models remove NAME
       models default MODEL
       models budget USER TOKENS|none
Use the language models of this computer. Without a command, list them.

  ask       ask a model, with the text or with standard input
  usage     show how many tokens were used on the last days; root sees those of all
  add       let everybody use the models of a provider, or only the named ones. The
            ADDRESS goes up to the version, as in https://api.example.com/v1. The key is
            read from the terminal, from standard input, or from a file, and nobody can
            see it afterwards. Doing it again without a key keeps the old one.
            With a FILE, the model runs on this computer, while somebody uses it. The
            context is how much text it can look at, 8K if not given; more needs more
            memory. The user 'models' has to be able to read the file.
  remove    forget a provider and its key
  default   choose the model for those who do not name one
  budget    the most tokens that a user can use each day; 'default' is for all others

  -h, --help    show this help

Only root can use the last four. Programs reach the models at http://127.0.0.1:4141/v1,
without a key, with the API of OpenAI (/chat/completions) or Anthropic (/messages),
depending on the provider. 'sandbox run --model=MODEL' does the same for a sandbox.
";

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let mut args = args::all();
    let result = match args.first().map(Vec::as_slice) {
        Some(b"serve") if args.len() == 1 => service::serve(),
        Some(b"relay") if args.len() == 1 => service::relay(),
        _ => {
            end_with_reader();
            let has_command = args.first().is_some_and(|word| !word.starts_with(b"-"));
            let command = has_command.then(|| args.remove(0));
            run(&String::from_utf8_lossy(&command.unwrap_or_default()), args)
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("models: {err}");
            ExitCode::FAILURE
        }
    }
}

struct Options {
    model: Option<String>,
    api: Option<String>,
    context: Option<u64>,
    key_file: Option<Vec<u8>>,
    has_no_key: bool,
    is_json: bool,
}

fn run(command: &str, args: Vec<Vec<u8>>) -> Result<()> {
    let found = KNOWN.parse(args)?;
    let mut options = Options {
        model: None,
        api: None,
        context: None,
        key_file: None,
        has_no_key: false,
        is_json: false,
    };
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        let text = String::from_utf8_lossy(&value).into_owned();
        match letter {
            'm' => options.model = Some(text),
            'a' => options.api = Some(text),
            'c' => {
                let context = number(&text).filter(|n| (1..=u32::MAX.into()).contains(n));
                options.context = Some(context.ok_or("the context is a number of tokens")?);
            }
            'k' => options.key_file = Some(value),
            'n' => options.has_no_key = true,
            'j' => options.is_json = true,
            _ => {
                print!("{HELP}");
                return Ok(());
            }
        }
    }
    let words = found
        .rest
        .iter()
        .map(|word| String::from_utf8_lossy(word).into_owned());
    let words: Vec<_> = words.collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let admin = |value: Value| ask("POST", "/admin", &value).map(|(answer, _)| answer);
    match (command, &*words) {
        ("" | "list", []) => list(options.is_json),
        ("ask", words) => answer(options.model.as_deref(), words),
        ("usage", []) => usage(options.is_json),
        ("add", [name, address, models @ ..]) => {
            let file = file_of(address)?;
            let key = match &file {
                Some(_) => None,
                None => read_key(&options)?,
            };
            if options.context.is_some() && file.is_none() {
                return Err("only a model on this computer has a context to choose".into());
            }
            let address = &*file.unwrap_or_else(|| (*address).to_owned());
            if key.is_some() && address.starts_with("http://") && !is_here(address) {
                eprintln!("models: the key goes over the network without encryption");
            }
            let answer = admin(json!({
                "do": "add",
                "name": name,
                "address": address,
                "api": options.api,
                "key": key,
                "context": options.context,
                "models": models,
            }))?;
            println!("{name}: {} models", answer["models"]);
            Ok(())
        }
        ("remove" | "default", [name]) => admin(json!({"do": command, "name": name})).map(drop),
        ("budget", [user, tokens]) => {
            let tokens = match *tokens {
                "none" => None,
                text => Some(number(text).ok_or_else(|| format!("not a number: '{text}'"))?),
            };
            let user = user_number(user)?;
            admin(json!({"do": "budget", "name": user, "tokens": tokens})).map(drop)
        }
        _ => Err("this needs other arguments; try 'models --help'".into()),
    }
}

/// The address for a file with a model.
fn file_of(address: &str) -> Result<Option<String>> {
    let is_file = !address.contains("://") && (address.ends_with(".gguf") || address.contains('/'));
    if !is_file {
        return Ok(None);
    }
    let place =
        fs::canonicalize(address).map_err(|err| format!("{address}: {}", describe(&err)))?;
    let place = place.to_str().ok_or("the path of the file is not UTF-8")?;
    Ok(Some(format!("{}{place}", engine::SCHEME)))
}

fn is_here(address: &str) -> bool {
    let place = address.strip_prefix("http://").unwrap_or(address);
    ["127.", "localhost"]
        .iter()
        .any(|start| place.starts_with(start))
}

/// With K or M for thousands or millions.
fn number(text: &str) -> Option<u64> {
    let (digits, factor) = match text.strip_suffix(['k', 'K']) {
        Some(digits) => (digits, 1000),
        None => match text.strip_suffix('M') {
            Some(digits) => (digits, 1_000_000),
            None => (text, 1),
        },
    };
    digits.parse::<u64>().ok()?.checked_mul(factor)
}

fn users() -> Vec<(String, String)> {
    let text = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let of_line = |line: &str| {
        let mut parts = line.split(':');
        Some((parts.next()?.to_owned(), parts.nth(1)?.to_owned()))
    };
    text.lines().filter_map(of_line).collect()
}

fn user_number(name: &str) -> Result<String> {
    if name == DEFAULT {
        return Ok(name.into());
    }
    let found = users()
        .into_iter()
        .find(|(own, number)| own == name || number == name);
    found
        .map(|(_, number)| number)
        .ok_or_else(|| format!("there is no user '{name}'"))
}

/// The key, or nothing to keep the old one.
fn read_key(options: &Options) -> Result<Option<String>> {
    if options.has_no_key {
        return Ok(Some(String::new()));
    }
    let mut key = String::new();
    let failed = |err: io::Error| format!("the key: {}", describe(&err));
    if let Some(file) = &options.key_file {
        key = fs::read_to_string(path(file)).map_err(failed)?;
    } else if io::stdin().is_terminal() {
        eprint!("Key (not shown; empty for none or the old one): ");
        let _ = io::stderr().flush();
        let keys = Keys::new().map_err(failed)?;
        loop {
            match keys.next(u64::MAX) {
                Some(b'\r' | b'\n') => break,
                Some(3 | 4) | None => return Err("given up".into()),
                Some(8 | 127) => drop(key.pop()),
                Some(byte) => key.push(byte.into()),
            }
        }
        eprintln!();
    } else {
        io::stdin().read_to_string(&mut key).map_err(failed)?;
    }
    let key = key.trim();
    Ok((!key.is_empty()).then(|| key.to_owned()))
}

fn list(is_json: bool) -> Result<()> {
    let (answer, _) = ask("GET", "/v1/models", &json!({}))?;
    if is_json {
        println!("{answer:#}");
        return Ok(());
    }
    let models = answer["data"].as_array().cloned().unwrap_or_default();
    if models.is_empty() {
        eprintln!("There are no models yet. Root can add some with 'models add'.");
    }
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let widest = models.iter().map(|model| text(&model["id"]).len()).max();
    for model in &models {
        let mark = if model["is_default"] == json!(true) {
            "  default"
        } else {
            ""
        };
        let (id, owner) = (text(&model["id"]), text(&model["owned_by"]));
        println!("{id:0$}  {owner}{mark}", widest.unwrap_or(0));
    }
    Ok(())
}

fn answer(model: Option<&str>, words: &[&str]) -> Result<()> {
    let mut text = words.join(" ");
    if text.is_empty() || !io::stdin().is_terminal() {
        let mut more = String::new();
        let read = io::stdin().read_to_string(&mut more);
        read.map_err(|err| format!("standard input: {}", describe(&err)))?;
        if !more.trim().is_empty() {
            text = format!("{text}\n\n{more}").trim().to_owned();
        }
    }
    if text.is_empty() {
        return Err("there is no question".into());
    }
    let (list, _) = ask("GET", "/v1/models", &json!({}))?;
    let name = model.unwrap_or(DEFAULT);
    let is_it = |model: &&Value| match name {
        DEFAULT => model["is_default"] == json!(true),
        _ => model["id"] == json!(name),
    };
    let chosen = list["data"]
        .as_array()
        .and_then(|list| list.iter().find(is_it));
    let messages = json!([{"role": "user", "content": text}]);
    let answer = match chosen.and_then(|model| model["api"].as_str()) {
        Some("anthropic") => {
            /// This API wants to know it.
            const LONGEST: u32 = 8192;
            let body = json!({"model": name, "max_tokens": LONGEST, "messages": messages});
            let (answer, _) = ask("POST", "/v1/messages", &body)?;
            let parts = answer["content"].as_array().cloned().unwrap_or_default();
            parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect()
        }
        _ => {
            let body = json!({"model": name, "messages": messages});
            let (answer, _) = ask("POST", "/v1/chat/completions", &body)?;
            let content = answer["choices"][0]["message"]["content"].as_str();
            content.unwrap_or_default().to_owned()
        }
    };
    println!("{}", answer.trim_end());
    Ok(())
}

fn usage(is_json: bool) -> Result<()> {
    let (answer, _) = ask("GET", "/usage", &json!({}))?;
    if is_json {
        println!("{answer:#}");
        return Ok(());
    }
    let users = users();
    println!(
        "{:10}  {:12} {:>8} {:>12} {:>12}  MODEL",
        "DAY", "USER", "REQUESTS", "INPUT", "OUTPUT"
    );
    for (day, found) in answer["days"].as_object().into_iter().flatten() {
        for (user, models) in found.as_object().into_iter().flatten() {
            let name = users.iter().find(|(_, number)| number == user);
            let name = name.map_or(&**user, |(name, _)| name);
            for (model, count) in models.as_object().into_iter().flatten() {
                let Count {
                    requests,
                    input,
                    output,
                } = Count::from_json(count);
                println!("{day:10}  {name:12} {requests:8} {input:12} {output:12}  {model}");
            }
        }
    }
    if let Some(budget) = answer["budget"].as_u64() {
        println!("\n{} of {budget} tokens used today", answer["used"]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ristux_programs::models::ADDRESS;

    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(number("20k"), Some(20_000));
        assert_eq!(number("3M"), Some(3_000_000));
        assert_eq!(number("7"), Some(7));
        assert_eq!(number("x"), None);
        assert!(HELP.contains(ADDRESS));
        assert!(is_here("http://localhost:8000/v1") && !is_here("http://10.0.0.1/v1"));
    }
}
