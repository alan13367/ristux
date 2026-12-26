//! `ip` like that of iproute2, for what the network here can do, and `ifup`, `ifdown`, and
//! `ifquery` for settings that stay.

mod settings;
mod show;

use std::{env, io, net::IpAddr, path::Path, process::ExitCode};

use ristux_programs::cards::{self, Card, Family, Kernel, PERMANENT, Route};
use ristux_programs::describe;
use show::Style;

const HELP: &str = "\
Usage: ip [OPTION]... OBJECT [COMMAND]
Show or change the network cards.

  ip address [show] [CARD] [up] [scope global]  the cards with their addresses
  ip address add|replace ADDRESS/LENGTH dev CARD
  ip address del ADDRESS/LENGTH dev CARD
  ip address flush dev CARD
  ip link [show] [CARD]                         the cards
  ip link set CARD up|down
  ip route [show] [NETWORK] [dev CARD]          the ways to other networks
  ip route get ADDRESS                          the one to a computer
  ip route add|replace NETWORK|default [via ADDRESS] [dev CARD] [src ADDRESS]
           [metric NUMBER]
  ip route del NETWORK|default [via ADDRESS] [dev CARD]
  ip route flush [NETWORK] [dev CARD]
  ip neighbour [show] [dev CARD]                computers nearby that have answered

  -4, -6              only IPv4 or IPv6; 'ip route' shows IPv4 without -6
  -br, -brief         a short table
  -d, -details        accepted, but there is nothing more to say
  -j, -json           JSON, and -p to make it readable
  -o, -oneline        each address or card in one line
  -s, -statistics     also how much was sent and received
  -V, -Version        show the version

Objects and commands can be shortened, as in 'ip a'. Changes need root and last until the next
start; /etc/network/interfaces has those that stay (see 'ifup --help'). 'ip address flush' also
ends DHCP on a card; 'ifup CARD' with 'inet dhcp' in that file starts it again. Addresses that a
router announces for IPv6 come back.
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

/// The length of a prefix. For IPv4, it can also be a mask.
fn parse_len(text: &str, family: Family) -> Option<u8> {
    if let Ok(len) = text.parse::<u8>() {
        return (len <= family.bits()).then_some(len);
    }
    let IpAddr::V4(mask) = text.parse().ok()? else {
        return None;
    };
    let bits = u32::from(mask);
    let is_mask = family == Family::V4 && bits.leading_ones() == bits.count_ones();
    is_mask.then_some(bits.count_ones() as u8)
}

/// An address with the length of its network, or one that is alone.
fn parse_address(text: &str) -> Result<(IpAddr, u8), Failure> {
    let (ip, len) = match text.split_once('/') {
        Some((ip, len)) => (ip, Some(len)),
        None => (text, None),
    };
    let found = ip.parse().ok().and_then(|ip| {
        let family = Family::of(ip);
        let len = len.map_or(Some(family.bits()), |len| parse_len(len, family))?;
        Some((ip, len))
    });
    found.ok_or_else(|| {
        let message = "any valid prefix is expected rather than";
        (1, format!("Error: {message} \"{text}\"."))
    })
}

/// The number for a scope, which can also be given as such.
fn parse_scope(text: &str) -> Result<u8, Failure> {
    match text {
        "global" | "universe" => Ok(cards::EVERYBODY),
        "link" => Ok(cards::NEARBY),
        "host" => Ok(cards::THIS_COMPUTER),
        _ => text.parse().map_err(|_| {
            wrong(format!(
                "Error: argument \"{text}\" is wrong: invalid \"scope\""
            ))
        }),
    }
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
    family: Option<Family>,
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

    /// The cards that the rest of the words chooses, and whether it is only about some of the
    /// addresses.
    fn chosen(&self) -> Result<(Vec<Card>, bool), Failure> {
        const PLAIN: [&str; 7] = [
            "up",
            "permanent",
            "dynamic",
            "primary",
            "secondary",
            "tentative",
            "deprecated",
        ];
        let (plain, words): (Vec<_>, Vec<_>) = self
            .words
            .iter()
            .cloned()
            .partition(|word| PLAIN.contains(&&**word));
        let has = |wanted: &str| plain.iter().any(|word| word == wanted);
        let pairs = pairs(&words, "dev", &["dev", "scope", "to"], &["type", "label"])?;
        let get = |wanted| pairs.iter().find(|(name, _)| *name == wanted);
        let mut cards = self.cards()?;
        if let Some((_, name)) = get("dev") {
            let missing = (1, format!("Device \"{name}\" does not exist."));
            cards.retain(|card| card.name == *name);
            if cards.is_empty() {
                return Err(missing);
            }
        }
        cards.retain(|card| card.is_up() || !has("up"));
        let scope = get("scope").map(|(_, scope)| parse_scope(scope));
        let scope = scope.transpose()?;
        let to = get("to").map(|(_, to)| parse_address(to)).transpose()?;
        for card in &mut cards {
            card.addresses.retain(|address| {
                let flag = |name, flag| !has(name) || address.flags & flag != 0;
                self.family.is_none_or(|it| it == Family::of(address.ip))
                    && scope.is_none_or(|scope| scope == address.scope)
                    && to.is_none_or(|(ip, len)| is_within(address.ip, ip, len))
                    && flag("permanent", PERMANENT)
                    && flag("tentative", cards::TENTATIVE)
                    && flag("deprecated", cards::DEPRECATED)
                    && (!has("dynamic") || address.flags & PERMANENT == 0)
                    // Every address is the first one of its network here.
                    && !has("secondary")
            });
        }
        let is_about_some = self.family.is_some()
            || scope.is_some()
            || to.is_some()
            || plain.iter().any(|word| word != "up");
        if is_about_some {
            cards.retain(|card| !card.addresses.is_empty());
        }
        Ok((cards, is_about_some))
    }

    fn address(&self, command: &str) -> Result<(), Failure> {
        if command == "show" {
            let (cards, is_about_some) = self.chosen()?;
            show::addresses(&cards, self.style, !is_about_some);
            return Ok(());
        }
        if command == "flush" {
            let (cards, _) = self.chosen()?;
            if !self.words.iter().any(|word| !word.starts_with('-')) {
                return Err(wrong("Flush requires arguments."));
            }
            return cards.iter().try_for_each(|card| {
                self.flush(card, self.family != Some(Family::V6))
                    .map_err(refused)
            });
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
        // How others are told about it makes no difference here.
        let words = self.words.iter().cloned();
        let words: Vec<_> = words
            .filter(|word| !["nodad", "noprefixroute", "home"].contains(&&**word))
            .collect();
        let pairs = pairs(&words, "local", &["dev", "local"], &ignored)?;
        let get = |wanted| pairs.iter().find(|(name, _)| *name == wanted);
        let Some((_, name)) = get("dev") else {
            return Err(wrong(
                "Not enough information: \"dev\" argument is required.",
            ));
        };
        let card = self.card(name)?;
        let (_, text) =
            get("local").ok_or_else(|| wrong("Not enough information: an address is required."))?;
        let mut wanted = parse_address(text)?;
        let is_v6 = wanted.0.is_ipv6();
        let result = if command == "del" {
            // The length can be left out.
            if !text.contains('/')
                && let Some(own) = card.addresses.iter().find(|own| own.ip == wanted.0)
            {
                wanted.1 = own.len;
            }
            self.kernel.remove_address(card.index, wanted)
        } else {
            let may_replace = command == "replace";
            self.kernel.add_address(card.index, wanted, may_replace)
        };
        result.map_err(|err| match (err.raw_os_error(), is_v6) {
            (Some(libc::EADDRNOTAVAIL), false) => (2, "Error: ipv4: Address not found.".into()),
            (Some(libc::EADDRNOTAVAIL), true) => (2, "Error: ipv6: address not found.".into()),
            (Some(libc::EEXIST), false) => (2, "Error: ipv4: Address already assigned.".into()),
            (Some(libc::EEXIST), true) => (2, "Error: ipv6: address already assigned.".into()),
            _ => refused(err),
        })
    }

    /// Removes all addresses that the cards have, and ends DHCP.
    fn flush(&self, card: &Card, has_v4: bool) -> io::Result<()> {
        if has_v4 && !card.is_loopback() {
            self.kernel.end_dhcp(&card.name)?;
        }
        for address in &card.addresses {
            let result = self
                .kernel
                .remove_address(card.index, (address.ip, address.len));
            match result {
                // It went with DHCP.
                Err(err) if err.raw_os_error() == Some(libc::EADDRNOTAVAIL) => {}
                result => result?,
            }
        }
        Ok(())
    }

    fn link(&self, command: &str) -> Result<(), Failure> {
        if command == "show" {
            show::links(&self.chosen()?.0, self.style);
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
        let words = self.words.iter().cloned();
        // The family of an address can be in front of it.
        let words: Vec<_> = words
            .filter(|word| !["onlink", "inet", "inet6", "unicast"].contains(&&**word))
            .collect();
        let ignored = ["proto", "protocol", "scope", "mtu", "type", "from", "pref"];
        let names = ["to", "dev", "via", "src", "metric", "table"];
        let pairs = pairs(&words, "to", &names, &ignored)?;
        let get = |wanted| {
            let mut found = pairs.iter().filter(|(name, _)| *name == wanted);
            found.next().map(|(_, value)| *value)
        };
        let ip = |name| {
            let ip = get(name).map(parse_address).transpose();
            ip.map(|ip| ip.map(|(ip, _)| ip))
        };
        let cards = self.cards()?;
        let card = match get("dev") {
            Some(name) => {
                let mut cards = cards.iter();
                let card = cards.find(|card| card.name == name);
                Some(card.ok_or_else(|| no_card(name))?.index)
            }
            None => None,
        };
        if command == "get" {
            let to = get("to").ok_or_else(|| wrong("need at least a destination address"))?;
            let (to, _) = parse_address(to)?;
            let route = self.kernel.route_to(to, card).map_err(refused)?;
            show::route_to(&cards, to, &route, self.style);
            return Ok(());
        }
        if get("table").is_some_and(|table| !["main", "254", "all"].contains(&table)) {
            return Err((2, "Error: ipv4: FIB table does not exist.".into()));
        }
        let gateway = ip("via")?;
        let (to, mut family) = match get("to") {
            None => (None, None),
            Some("default" | "any" | "all") => (None, None),
            Some(text) => {
                let (ip, len) = parse_address(text)?;
                let to = (len > 0).then_some((ip, len));
                (to, Some(Family::of(ip)))
            }
        };
        family = family.or(self.family).or(gateway.map(Family::of));
        let route = Route {
            to,
            gateway,
            card,
            source: ip("src")?,
            cost: match get("metric") {
                Some(text) => Some(text.parse().map_err(|_| {
                    wrong(format!(
                        "Error: argument \"{text}\" is wrong: \"metric\" value is invalid"
                    ))
                })?),
                None => None,
            },
            ..Route::default()
        };
        let usual = family.unwrap_or(Family::V4);
        match command {
            "show" | "flush" => {
                let is_wanted = |(family, it): &(Family, Route)| {
                    *family == usual
                        && (get("to").is_none() || get("to") == Some("all") || it.to == route.to)
                        && (card.is_none() || it.card == card)
                        && (gateway.is_none() || it.gateway == gateway)
                };
                let mut routes = self.kernel.routes().map_err(refused)?;
                routes.retain(is_wanted);
                if command == "show" {
                    show::routes(&cards, &routes, self.style);
                    return Ok(());
                }
                if pairs.is_empty() {
                    return Err(wrong("\"ip route flush\" requires arguments."));
                }
                // Those that come from the addresses go with them.
                let routes = routes.iter().filter(|(_, route)| route.origin != 2);
                routes
                    .map(|(family, route)| self.kernel.remove_route(*family, route))
                    .try_for_each(|result| result.map_err(refused))
            }
            _ if get("to").is_none() => Err(wrong("need at least a destination address")),
            "del" => self.kernel.remove_route(usual, &route).map_err(refused),
            _ => {
                let result = self.kernel.add_route(usual, &route, command == "replace");
                result.map_err(|err| match err.raw_os_error() {
                    Some(libc::ENETUNREACH) => (2, "Error: Nexthop has invalid gateway.".into()),
                    _ => refused(err),
                })
            }
        }
    }

    fn neighbors(&self) -> Result<(), Failure> {
        let pairs = pairs(self.words, "to", &["to", "dev"], &["nud"])?;
        let get = |wanted| {
            let found = pairs.iter().find(|(name, _)| *name == wanted);
            found.map(|(_, value)| *value)
        };
        let to = get("to").map(parse_address).transpose()?;
        let cards = self.cards()?;
        let mut all = self.kernel.neighbors().map_err(refused)?;
        all.retain(|it| {
            let mut cards = cards.iter();
            let card = cards.find(|card| card.index == it.card);
            get("dev").is_none_or(|name| card.is_some_and(|card| card.name == name))
                && self.family.is_none_or(|family| family == Family::of(it.ip))
                && to.is_none_or(|(ip, len)| is_within(it.ip, ip, len))
        });
        show::neighbors(&cards, &all, self.style);
        Ok(())
    }
}

/// Whether the first bits of an address are those of a network.
fn is_within(ip: IpAddr, network: IpAddr, len: u8) -> bool {
    let bits = |ip| match ip {
        IpAddr::V4(ip) => u128::from(u32::from(ip)) << 96,
        IpAddr::V6(ip) => u128::from(ip),
    };
    let different = bits(ip) ^ bits(network);
    Family::of(ip) == Family::of(network) && different.leading_zeros() >= len.into()
}

fn run(args: &[String]) -> Result<(), Failure> {
    let mut style = Style::default();
    let mut family = None;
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
            "4" => family = Some(Family::V4),
            "6" => family = Some(Family::V6),
            "d" | "details" | "c" | "color" | "N" | "Numeric" | "h" | "human" => {}
            "c=never" | "c=auto" | "c=always" | "color=never" | "color=auto" | "color=always" => {}
            "f" | "family" => match rest {
                [name, rest @ ..] if name == "inet" || name == "inet6" => {
                    let is_v6 = name == "inet6";
                    family = Some(if is_v6 { Family::V6 } else { Family::V4 });
                    words = rest;
                }
                // Other families have no addresses here.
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
        "change" => "replace",
        "append" => "add",
        command => command,
    };
    if object == "help" || command == "help" {
        print!("{HELP}");
        return Ok(());
    }
    let call = Call {
        kernel: Kernel::new().map_err(refused)?,
        style,
        family,
        words: rest,
    };
    match object {
        "address" => call.address(command),
        "link" => call.link(command),
        "route" => call.route(command),
        _ => call.neighbors(),
    }
}

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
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
        let ip: IpAddr = "10.1.2.3".parse().unwrap();
        assert_eq!(parse_address("10.1.2.3/24").unwrap(), (ip, 24));
        assert_eq!(parse_address("10.1.2.3").unwrap(), (ip, 32));
        assert_eq!(parse_address("10.1.2.3/255.255.0.0").unwrap(), (ip, 16));
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        assert_eq!(parse_address("2001:db8::1/64").unwrap(), (v6, 64));
        assert_eq!(parse_address("2001:db8::1").unwrap(), (v6, 128));
        for wrong in [
            "10.1.2.3/33",
            "10.1.2/24",
            "::1/129",
            "::1/255.0.0.0",
            "10.0.0.1/255.0.255.0",
        ] {
            assert!(parse_address(wrong).is_err(), "{wrong}");
        }
        assert!(is_within(ip, "10.1.0.0".parse().unwrap(), 16));
        assert!(!is_within(ip, "10.2.0.0".parse().unwrap(), 16));
        assert!(!is_within(ip, "::".parse().unwrap(), 0));
        assert!(is_within(v6, "2001:db8::".parse().unwrap(), 32));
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
