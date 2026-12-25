//! `ip` like that of iproute2, for what the network here can do, and `ifup`, `ifdown`, and
//! `ifquery` for settings that stay.
//!
//! A card has one address at a time, and there are no routes besides those that follow from the
//! addresses and the routers.

mod cards;
mod settings;
mod show;

use std::{env, io, net::Ipv4Addr, path::Path, process::ExitCode};

use cards::{Card, Kernel};
use ristux_programs::describe;
use show::Style;

const HELP: &str = "\
Usage: ip [OPTION]... OBJECT [COMMAND]
Show or change the network cards.

  ip address [show] [CARD]                      the cards with their addresses
  ip address add|replace ADDRESS/LENGTH dev CARD
  ip address del ADDRESS/LENGTH dev CARD
  ip address flush dev CARD
  ip link [show] [CARD]                         the cards
  ip link set CARD up|down
  ip route [show]                               the ways to other networks
  ip route get ADDRESS                          the one to a computer
  ip route add|replace default via ADDRESS [dev CARD]
  ip route del default [via ADDRESS] [dev CARD]
  ip neighbour [show] [dev CARD]                computers nearby that have answered

  -4                  only IPv4, which is all there is
  -br, -brief         a short table
  -d, -details        accepted, but there is nothing more to say
  -j, -json           JSON, and -p to make it readable
  -o, -oneline        each card in one line
  -s, -statistics     also how much was sent and received
  -V, -Version        show the version

Objects and commands can be shortened, as in 'ip a'. Changes need root and last until the next
start; /etc/network/interfaces has those that stay (see 'ifup --help'). A card has one address:
'ip address replace' changes it. 'ifup CARD' with 'inet dhcp' in that file lets DHCP decide
again.
";

/// What went wrong, and the status to end with. They are those of iproute2.
type Failure = (u8, String);

const WRONG_USE: u8 = 255;

fn wrong(message: impl Into<String>) -> Failure {
    (WRONG_USE, message.into())
}

/// What iproute2 says when the kernel refuses something.
fn refused(err: io::Error) -> Failure {
    (2, format!("RTNETLINK answers: {}", describe(&err)))
}

fn no_card(name: &str) -> Failure {
    (1, format!("Cannot find device \"{name}\""))
}

/// Which of the words is meant by one that may be shortened.
fn meant<'a>(word: &str, all: &[&'a str]) -> Option<&'a str> {
    all.iter()
        .copied()
        .find(|full| full.starts_with(word) && !word.is_empty())
}

/// The bits of a mask, which can be written as a number or as an address.
fn parse_len(text: &str) -> Option<u8> {
    if let Ok(len) = text.parse::<u8>() {
        return (len <= 32).then_some(len);
    }
    let bits = u32::from(text.parse::<Ipv4Addr>().ok()?);
    (bits.leading_ones() == bits.count_ones()).then_some(bits.count_ones() as u8)
}

fn parse_address(text: &str) -> Result<(Ipv4Addr, u8), Failure> {
    let (ip, len) = text.split_once('/').unwrap_or((text, "32"));
    let failure = || {
        let message = "any valid prefix is expected rather than";
        (1, format!("Error: {message} \"{text}\"."))
    };
    Ok((
        ip.parse().map_err(|_| failure())?,
        parse_len(len).ok_or_else(failure)?,
    ))
}

/// The words after a command, as names with values. A word that is not a name is the value of
/// `usual`.
fn pairs<'a>(
    words: &'a [String],
    usual: &'a str,
    names: &[&'a str],
    ignored: &[&str],
) -> Result<Vec<(&'a str, &'a str)>, Failure> {
    let mut found: Vec<(&str, &str)> = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let name = names.iter().find(|name| *name == word);
        let is_ignored = ignored.contains(&&**word);
        let pair = if name.is_some() || is_ignored {
            let value = words.next();
            let value =
                value.ok_or_else(|| wrong("Command line is not complete. Try option \"help\""))?;
            (name.copied().unwrap_or(""), &**value)
        } else {
            (usual, &**word)
        };
        if !pair.0.is_empty() && found.iter().any(|(name, _)| *name == pair.0) {
            let message = format!(
                "Error: either \"{}\" is duplicate, or \"{word}\" is a garbage.",
                pair.0
            );
            return Err(wrong(message));
        }
        found.push(pair);
    }
    Ok(found)
}

struct Call<'a> {
    kernel: Kernel,
    style: Style,
    words: &'a [String],
}

impl Call<'_> {
    fn cards(&self) -> Result<Vec<Card>, Failure> {
        self.kernel.cards().map_err(refused)
    }

    fn card(&self, name: &str) -> Result<Card, Failure> {
        let mut cards = self.cards()?.into_iter();
        cards
            .find(|card| card.name == name)
            .ok_or_else(|| no_card(name))
    }

    /// The cards that the rest of the words chooses.
    fn chosen(&self) -> Result<Vec<Card>, Failure> {
        let mut words = self.words.to_vec();
        let is_up_only = words.iter().any(|word| word == "up");
        words.retain(|word| word != "up");
        let pairs = pairs(&words, "dev", &["dev"], &["scope", "type", "label"])?;
        let mut cards = self.cards()?;
        if let Some((_, name)) = pairs.iter().find(|(name, _)| *name == "dev") {
            let missing = (1, format!("Device \"{name}\" does not exist."));
            cards.retain(|card| card.name == *name);
            if cards.is_empty() {
                return Err(missing);
            }
        }
        cards.retain(|card| card.is_up() || !is_up_only);
        Ok(cards)
    }

    fn address(&self, command: &str) -> Result<(), Failure> {
        if command == "show" {
            show::addresses(&self.chosen()?, self.style);
            return Ok(());
        }
        let ignored = [
            "broadcast",
            "brd",
            "scope",
            "label",
            "metric",
            "valid_lft",
            "preferred_lft",
        ];
        let pairs = pairs(self.words, "local", &["dev", "local"], &ignored)?;
        let get = |wanted| pairs.iter().find(|(name, _)| *name == wanted);
        let Some((_, name)) = get("dev") else {
            return Err(wrong(
                "Not enough information: \"dev\" argument is required.",
            ));
        };
        let card = self.card(name)?;
        if command == "flush" {
            // Without an address, there is nothing to do.
            return match card.address {
                Some(_) => self.kernel.remove_address(name).map_err(refused),
                None => Ok(()),
            };
        }
        let (_, text) =
            get("local").ok_or_else(|| wrong("Not enough information: an address is required."))?;
        let wanted @ (ip, len) = parse_address(text)?;
        match (command, card.address) {
            ("del", Some(own)) if own == wanted || own.0 == ip && !text.contains('/') => {
                self.kernel.remove_address(name).map_err(refused)
            }
            ("del", _) => Err((2, "Error: ipv4: Address not found.".into())),
            ("add", Some(own)) if own == wanted => {
                Err((2, "Error: ipv4: Address already assigned.".into()))
            }
            ("add", Some((own, own_len))) => Err((
                2,
                format!(
                    "Error: {name} has the address {own}/{own_len}, and there can be only one \
                     here. Use 'ip address replace' to change it."
                ),
            )),
            _ => self.kernel.set_address(name, ip, len).map_err(refused),
        }
    }

    fn link(&self, command: &str) -> Result<(), Failure> {
        if command == "show" {
            show::links(&self.chosen()?, self.style);
            return Ok(());
        }
        let (mut name, mut is_on) = (None, None);
        let mut words = self.words.iter();
        while let Some(word) = words.next() {
            match &**word {
                "up" => is_on = Some(true),
                "down" => is_on = Some(false),
                "dev" => name = words.next(),
                _ if name.is_none() => name = Some(word),
                _ => return Err((2, format!("Error: '{word}' cannot be changed here."))),
            }
        }
        let name =
            name.ok_or_else(|| wrong("Not enough information: \"dev\" argument is required."))?;
        self.card(name)?;
        match is_on {
            Some(is_on) => self.kernel.turn(name, is_on).map_err(refused),
            None => Ok(()),
        }
    }

    fn route(&self, command: &str) -> Result<(), Failure> {
        if command == "get" {
            let to = self.words.iter().find(|word| *word != "to");
            let to = to.ok_or_else(|| wrong("need at least a destination address"))?;
            let (to, _) = parse_address(to)?;
            return match show::route_to(&self.cards()?, to, self.style) {
                true => Ok(()),
                false => Err((2, "RTNETLINK answers: Network is unreachable".into())),
            };
        }
        let ignored = [
            "proto", "protocol", "scope", "src", "metric", "table", "mtu", "type",
        ];
        let words: Vec<_> = self
            .words
            .iter()
            .filter(|word| *word != "onlink")
            .cloned()
            .collect();
        let pairs = pairs(&words, "to", &["to", "dev", "via"], &ignored)?;
        let get = |wanted| {
            let found = pairs.iter().find(|(name, _)| *name == wanted);
            found.map(|(_, value)| *value)
        };
        let card = get("dev");
        if let Some(name) = card {
            self.card(name)?;
        }
        let is_default = matches!(get("to"), Some("default" | "0.0.0.0/0" | "any" | "all"));
        if command == "show" {
            let mut cards = self.cards()?;
            cards.retain(|it| card.is_none_or(|name| it.name == name));
            if is_default {
                cards.retain(|card| card.gateway.is_some());
            }
            show::routes(&cards, self.style);
            return Ok(());
        }
        let gateway = get("via").map(parse_address).transpose()?.map(|(ip, _)| ip);
        match command {
            "flush" => Err((
                2,
                "Error: only the default route can be removed here.".into(),
            )),
            _ if !is_default => Err((
                2,
                "Error: only the default route can be changed here. Others follow from the \
                 addresses of the cards."
                    .into(),
            )),
            "del" => self.kernel.set_route(false, gateway, card).map_err(refused),
            _ if gateway.is_none() => Err((2, "Error: a router is needed, with 'via'.".into())),
            "add" => self.kernel.set_route(true, gateway, card).map_err(refused),
            _ => {
                // Only that of the same card is replaced.
                let cards = self.cards()?;
                let near = |it: &&Card| match card {
                    Some(name) => it.name == name,
                    None => gateway.is_some_and(|gateway| it.is_near(gateway)),
                };
                let name = cards.iter().find(near).filter(|it| it.gateway.is_some());
                if let Some(it) = name {
                    // It may only go if the new one is possible.
                    if gateway.is_some_and(|gateway| !it.is_near(gateway)) {
                        return Err(refused(io::Error::from_raw_os_error(libc::ENETUNREACH)));
                    }
                    let removed = self.kernel.set_route(false, None, Some(&it.name));
                    removed.map_err(refused)?;
                }
                self.kernel.set_route(true, gateway, card).map_err(refused)
            }
        }
    }
}

fn run(args: &[String]) -> Result<(), Failure> {
    let mut style = Style::default();
    let mut words = args;
    while let [option, rest @ ..] = words
        && let Some(name) = option.strip_prefix('-')
    {
        words = rest;
        match name.strip_prefix('-').unwrap_or(name) {
            "j" | "json" | "js" => style.is_json = true,
            "p" | "pretty" => style.is_pretty = true,
            "br" | "brief" => style.is_brief = true,
            "o" | "oneline" => style.is_short = true,
            "s" | "stats" | "statistics" => style.has_numbers = true,
            "4" | "d" | "details" | "c" | "color" | "N" | "Numeric" | "h" | "human" => {}
            "c=never" | "c=auto" | "c=always" | "color=never" | "color=auto" | "color=always" => {}
            "6" => return Ok(()),
            "f" | "family" => match rest {
                [family, rest @ ..] if family == "inet" => words = rest,
                [_, ..] => return Ok(()),
                [] => return Err(wrong("Command line is not complete. Try option \"help\"")),
            },
            "V" | "Version" => {
                println!("ip utility, Ristux {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "help" => {
                print!("{HELP}");
                return Ok(());
            }
            _ => {
                let message = format!("Option \"{option}\" is unknown, try \"ip -help\".");
                return Err(wrong(message));
            }
        }
    }
    let [object, rest @ ..] = words else {
        eprint!("{HELP}");
        return Err(wrong(""));
    };
    let objects = ["address", "route", "link", "neighbour", "neighbor", "help"];
    let Some(object) = meant(object, &objects) else {
        let message = format!("Object \"{object}\" is unknown, try \"ip help\".");
        return Err((1, message));
    };
    let commands: &[&str] = match object {
        "address" => &[
            "add", "change", "replace", "del", "delete", "flush", "show", "list", "lst", "help",
        ],
        "link" => &["set", "show", "list", "lst", "help"],
        "route" => &[
            "add", "append", "change", "replace", "del", "delete", "flush", "get", "show", "list",
            "lst", "help",
        ],
        _ => &["show", "list", "lst", "help"],
    };
    let (command, rest) = match rest {
        [] => ("show", rest),
        [word, others @ ..] => match meant(word, commands) {
            Some(command) => (command, others),
            None if word == "dev" => ("show", rest),
            None => {
                let message = format!("Command \"{word}\" is unknown, try \"ip {object} help\".");
                return Err(wrong(message));
            }
        },
    };
    let command = match command {
        "delete" => "del",
        "list" | "lst" => "show",
        "change" | "append" => "replace",
        command => command,
    };
    if object == "help" || command == "help" {
        print!("{HELP}");
        return Ok(());
    }
    let call = Call {
        kernel: Kernel::new().map_err(refused)?,
        style,
        words: rest,
    };
    match object {
        "address" => call.address(command),
        "link" => call.link(command),
        "route" => call.route(command),
        _ => {
            let pairs = pairs(rest, "to", &["to", "dev"], &["nud"])?;
            let card = pairs.iter().find(|(name, _)| *name == "dev");
            show::neighbors(card.map(|(_, name)| *name), style);
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let mut args = env::args_os().map(|arg| arg.to_string_lossy().into_owned());
    let name = args.next().unwrap_or_default();
    let name = Path::new(&name)
        .file_name()
        .map(|name| name.to_string_lossy());
    let args: Vec<_> = args.collect();
    if let Some(program @ ("ifup" | "ifdown" | "ifquery")) = name.as_deref() {
        return match settings::run(program, &args) {
            Ok(status) => ExitCode::from(status),
            Err(message) => {
                eprintln!("{program}: {message}");
                ExitCode::FAILURE
            }
        };
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err((status, message)) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            ExitCode::from(status)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_words() {
        let all = ["address", "add", "route"];
        assert_eq!(meant("a", &all), Some("address"));
        assert_eq!(meant("r", &all), Some("route"));
        assert_eq!(meant("", &all), None);
        assert_eq!(meant("routes", &all), None);
    }

    #[test]
    fn addresses() {
        let ip = Ipv4Addr::new(10, 1, 2, 3);
        assert_eq!(parse_address("10.1.2.3/24").unwrap(), (ip, 24));
        assert_eq!(parse_address("10.1.2.3").unwrap(), (ip, 32));
        assert_eq!(parse_address("10.1.2.3/255.255.0.0").unwrap(), (ip, 16));
        assert!(parse_address("10.1.2.3/33").is_err());
        assert!(parse_address("10.1.2/24").is_err());
        assert_eq!(cards::network(ip, 8), Ipv4Addr::new(10, 0, 0, 0));
        assert_eq!(cards::network(ip, 0), Ipv4Addr::UNSPECIFIED);
        assert_eq!(cards::broadcast(ip, 24), Ipv4Addr::new(10, 1, 2, 255));
        assert_eq!(cards::broadcast(ip, 32), ip);
    }

    #[test]
    fn names_with_values() {
        let words: Vec<String> = ["10.0.0.1/8", "brd", "+", "dev", "eth0"]
            .map(str::to_owned)
            .into();
        let found = pairs(&words, "local", &["dev", "local"], &["brd"]).unwrap();
        assert_eq!(found, [("local", "10.0.0.1/8"), ("", "+"), ("dev", "eth0")]);
        assert!(pairs(&words[..4], "local", &["dev"], &["brd"]).is_err());
        assert!(pairs(&words[3..], "dev", &["dev"], &[]).is_ok());
        let twice = [words[0].clone(), words[0].clone()];
        assert!(pairs(&twice, "local", &["dev"], &[]).is_err());
    }
}
