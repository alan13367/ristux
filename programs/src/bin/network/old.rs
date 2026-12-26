//! `ifconfig`, `route`, `arp`, and `netstat`, as net-tools has them.

use std::{
    collections::HashMap,
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs},
    thread,
    time::Duration,
};

use ristux_programs::{
    args::{self, Known},
    cards::{Card, Family, HAS_LINK, IS_LOOPBACK, IS_UP, Kernel, NEARBY, Route, THIS_COMPUTER},
    describe,
    sockets::{self, Socket},
};

use crate::{Outcome, options};

const IFCONFIG_HELP: &str = "\
Usage: ifconfig [-a] [-s] [CARD [ADDRESS] [SETTING]...]
Show or change the network cards.

  -a       also those that are off
  -s       a short list

  up, down                    turn the card on or off
  ADDRESS[/LENGTH] [netmask MASK]   the address for IPv4
  add ADDRESS/LENGTH, del ADDRESS/LENGTH   one more address, or one less

What is changed here is forgotten at the next start. See 'ip' and /etc/network/interfaces.
";

fn failed(what: &str) -> impl Fn(io::Error) -> (u8, String) + '_ {
    move |err| (1, format!("{what}: {}", describe(&err)))
}

fn mask(len: u8) -> Ipv4Addr {
    u32::MAX
        .checked_shl(32 - u32::from(len))
        .unwrap_or(0)
        .into()
}

/// The number of ones at the start of a mask, if it is one.
fn len_of(mask: Ipv4Addr) -> Option<u8> {
    let bits = u32::from(mask);
    (bits.leading_ones() + bits.trailing_zeros() >= 32).then_some(bits.leading_ones() as u8)
}

/// A number of bytes as people say it, such as `1.3 GiB`.
fn spoken(bytes: u64) -> String {
    let names = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut size = bytes as f64;
    let mut index = 0;
    while size >= 1024.0 && index + 1 < names.len() {
        size /= 1024.0;
        index += 1;
    }
    format!("{:.1} {}", (size * 10.0).floor() / 10.0, names[index])
}

/// All numbers about traffic of a card: eight for what came in, and eight for what went out.
fn traffic(name: &str) -> [u64; 16] {
    let text = fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let mut lines = text.lines().filter_map(|it| it.split_once(':'));
    let numbers = lines.find(|it| it.0.trim() == name).map_or("", |it| it.1);
    let mut numbers = numbers.split_whitespace().map(|it| it.parse().unwrap_or(0));
    std::array::from_fn(|_| numbers.next().unwrap_or(0))
}

const FLAGS: [(u32, &str, char); 12] = [
    (1, "UP", 'U'),
    (2, "BROADCAST", 'B'),
    (4, "DEBUG", 'D'),
    (8, "LOOPBACK", 'L'),
    (0x10, "POINTOPOINT", 'P'),
    (0x20, "NOTRAILERS", 'N'),
    (0x40, "RUNNING", 'R'),
    (0x80, "NOARP", 'O'),
    (0x100, "PROMISC", 'P'),
    (0x200, "ALLMULTI", 'A'),
    (0x400, "MASTER", 'm'),
    (0x1000, "MULTICAST", 'M'),
];

/// What older programs know about a card, which have one flag for both kinds of a link.
fn flags(card: &Card) -> u32 {
    let is_running = card.flags & HAS_LINK != 0 || card.flags & (IS_UP | IS_LOOPBACK) == 9;
    card.flags & 0xffbf | if is_running { 0x40 } else { 0 }
}

fn show_card(card: &Card) {
    let flags = flags(card);
    let names: Vec<_> = FLAGS
        .iter()
        .filter(|it| flags & it.0 != 0)
        .map(|it| it.1)
        .collect();
    println!(
        "{}: flags={flags}<{}>  mtu {}",
        card.name,
        names.join(","),
        card.mtu
    );
    for address in &card.addresses {
        match address.ip {
            IpAddr::V4(ip) => {
                let everybody = match address.everybody {
                    Some(it) if !card.is_loopback() => format!("  broadcast {it}"),
                    None if card.flags & 2 != 0 && address.len < 31 => {
                        let last = u32::from(ip) | !u32::from(mask(address.len));
                        format!("  broadcast {}", Ipv4Addr::from(last))
                    }
                    _ => String::new(),
                };
                println!(
                    "        inet {ip}  netmask {}{everybody}",
                    mask(address.len)
                );
            }
            IpAddr::V6(ip) => {
                let (number, name) = match address.scope {
                    NEARBY => (0x20, "link"),
                    THIS_COMPUTER => (0x10, "host"),
                    200 => (0x40, "site"),
                    _ => (0, "global"),
                };
                println!(
                    "        inet6 {ip}  prefixlen {}  scopeid {number:#x}<{name}>",
                    address.len
                );
            }
        }
    }
    match card.is_loopback() {
        true => println!("        loop  txqueuelen 1000  (Local Loopback)"),
        false => println!("        ether {}  txqueuelen 1000  (Ethernet)", card.mac),
    }
    let it = traffic(&card.name);
    println!(
        "        RX packets {}  bytes {} ({})",
        it[1],
        it[0],
        spoken(it[0])
    );
    println!(
        "        RX errors {}  dropped {}  overruns {}  frame {}",
        it[2], it[3], it[4], it[5]
    );
    println!(
        "        TX packets {}  bytes {} ({})",
        it[9],
        it[8],
        spoken(it[8])
    );
    println!(
        "        TX errors {}  dropped {} overruns {}  carrier {}  collisions {}\n",
        it[10], it[11], it[12], it[14], it[13]
    );
}

fn list_cards(cards: &[Card], title: &str) {
    println!("{title}      MTU    RX-OK RX-ERR RX-DRP RX-OVR    TX-OK TX-ERR TX-DRP TX-OVR Flg");
    for card in cards {
        let it = traffic(&card.name);
        let flags = flags(card);
        // Everything that is on, in the order of the alphabet, as net-tools has it.
        let order = [
            (8, 'L'),
            (2, 'B'),
            (0x1000, 'M'),
            (0x80, 'O'),
            (0x40, 'R'),
            (1, 'U'),
        ];
        let letters: String = order
            .iter()
            .filter(|it| flags & it.0 != 0)
            .map(|it| it.1)
            .collect();
        println!(
            "{:<15} {:5} {:8} {:6} {:6} {:<6} {:8} {:6} {:6} {:6} {letters}",
            card.name, card.mtu, it[1], it[2], it[3], it[4], it[9], it[10], it[11], it[12]
        );
    }
}

/// An address, by its number or its name.
fn look_up(text: &str, family: Option<Family>) -> Result<IpAddr, (u8, String)> {
    if let Ok(ip) = text.parse() {
        return Ok(ip);
    }
    let found = (text, 0)
        .to_socket_addrs()
        .into_iter()
        .flatten()
        .map(|it| it.ip());
    let mut found = found.filter(|it| family.is_none_or(|family| Family::of(*it) == family));
    found
        .next()
        .ok_or_else(|| (1, format!("{text}: Host name lookup failure")))
}

pub fn ifconfig() -> Outcome {
    let words: Vec<String> = args::all()
        .iter()
        .map(|it| String::from_utf8_lossy(it).into_owned())
        .collect();
    let mut rest = Vec::new();
    let (mut shows_all, mut is_short) = (false, false);
    for word in words {
        match word.as_str() {
            "-a" => shows_all = true,
            "-s" => is_short = true,
            "-v" => {}
            "-h" | "--help" | "-?" => {
                print!("{IFCONFIG_HELP}");
                return Ok(0);
            }
            "-V" | "--version" => {
                println!("ifconfig (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            // A dash before `arp` turns something off.
            _ if word.starts_with('-') && rest.is_empty() => {
                let text = format!(
                    "option `{word}' not recognised.\nifconfig: `--help' gives usage information."
                );
                return Err((1, text));
            }
            _ => rest.push(word),
        }
    }
    let kernel = Kernel::new().map_err(failed("socket"))?;
    let mut cards = kernel.cards().map_err(failed("netlink"))?;
    let Some(name) = rest.first() else {
        cards.retain(|it| shows_all || it.is_up());
        cards.sort_by(|a, b| a.name.cmp(&b.name));
        match is_short {
            true => list_cards(&cards, "Iface"),
            false => cards.iter().for_each(show_card),
        }
        return Ok(0);
    };
    let Some(card) = cards.iter().find(|it| it.name == *name) else {
        let text = "error fetching interface information: Device not found";
        eprintln!("{name}: {text}");
        return Ok(1);
    };
    if rest.len() == 1 {
        match is_short {
            true => list_cards(std::slice::from_ref(card), "Iface"),
            false => show_card(card),
        }
        return Ok(0);
    }
    let mut wanted: Option<(Ipv4Addr, Option<u8>)> = None;
    let mut new_len = None;
    let mut words = rest[1..].iter();
    let mut turned = None;
    while let Some(word) = words.next() {
        let mut next = || {
            words
                .next()
                .ok_or_else(|| (1, format!("{word}: a value is missing\n{IFCONFIG_HELP}")))
        };
        let pair = |text: &str| -> Result<(IpAddr, u8), (u8, String)> {
            let (ip, len) = text.split_once('/').unwrap_or((text, ""));
            let ip = look_up(ip, None)?;
            let most = Family::of(ip).bits();
            let len = if len.is_empty() {
                Some(most)
            } else {
                len.parse().ok()
            };
            let len = len.filter(|it| *it <= most);
            Ok((
                ip,
                len.ok_or_else(|| (1, format!("{text}: bad length of the network")))?,
            ))
        };
        match word.as_str() {
            "up" => turned = Some(true),
            "down" => turned = Some(false),
            "netmask" => {
                let text = next()?;
                let len = text.parse().ok().and_then(len_of);
                new_len = Some(len.ok_or_else(|| (1, format!("{text}: Invalid argument")))?);
            }
            "add" => {
                let text = next()?;
                let ip = pair(text)?;
                kernel
                    .add_address(card.index, ip, false)
                    .map_err(failed("SIOCSIFADDR"))?;
            }
            "del" => {
                let text = next()?;
                let mut ip = pair(text)?;
                if !text.contains('/')
                    && let Some(own) = card.addresses.iter().find(|it| it.ip == ip.0)
                {
                    ip.1 = own.len;
                }
                kernel
                    .remove_address(card.index, ip)
                    .map_err(failed("SIOCDIFADDR"))?;
            }
            "mtu" => {
                if next()?.parse() != Ok(card.mtu) {
                    return Err((
                        1,
                        "SIOCSIFMTU: the length of packets cannot be changed".into(),
                    ));
                }
            }
            "hw" => {
                return Err((
                    1,
                    "SIOCSIFHWADDR: the address of a card cannot be changed".into(),
                ));
            }
            // The kernel finds these out itself.
            "broadcast" | "metric" | "txqueuelen" => drop(next()?),
            "arp" | "-arp" | "multicast" | "allmulti" | "-allmulti" | "-broadcast" | "inet" => {}
            text => {
                let (ip, len) = text.split_once('/').unwrap_or((text, ""));
                let IpAddr::V4(ip) = look_up(ip, Some(Family::V4))? else {
                    return Err((1, format!("{text}: use 'add' for addresses of IPv6")));
                };
                let len: Option<u8> = len.parse().ok().filter(|it| *it <= 32);
                wanted = Some((ip, len));
                turned = turned.or(Some(true));
            }
        }
    }
    let old: Vec<_> = card.addresses.iter().filter(|it| it.ip.is_ipv4()).collect();
    if let Some((ip, len)) = wanted {
        // Without a mask, the first number says how big the network is, as it was once.
        let usual = match ip.octets()[0] {
            0..=127 => 8,
            128..=191 => 16,
            _ => 24,
        };
        let len = new_len.or(len).unwrap_or(usual);
        kernel.end_dhcp(name).map_err(failed("SIOCSIFADDR"))?;
        for it in &old {
            let _ = kernel.remove_address(card.index, (it.ip, it.len));
        }
        if !ip.is_unspecified() {
            let ip = (ip.into(), len);
            kernel
                .add_address(card.index, ip, true)
                .map_err(failed("SIOCSIFADDR"))?;
        }
    } else if let Some(len) = new_len {
        let own = old.first().ok_or((
            1,
            String::from("SIOCSIFNETMASK: Cannot assign requested address"),
        ))?;
        kernel
            .remove_address(card.index, (own.ip, own.len))
            .map_err(failed("SIOCSIFNETMASK"))?;
        kernel
            .add_address(card.index, (own.ip, len), true)
            .map_err(failed("SIOCSIFNETMASK"))?;
    }
    if let Some(is_on) = turned {
        kernel.turn(name, is_on).map_err(failed("SIOCSIFFLAGS"))?;
    }
    Ok(0)
}

const ROUTE_HELP: &str = "\
Usage: route [-n] [-e] [-4|-6]
       route add|del [-net|-host] TARGET[/LENGTH] [netmask MASK] [gw GATEWAY] [metric N] [dev CARD]
Show or change where packets go. TARGET is a network, a computer, or `default`.

  -n   numbers instead of names
  -e   the columns that netstat -r has
";

fn name_of(ip: IpAddr, is_numeric: bool, names: &mut HashMap<IpAddr, String>) -> String {
    if is_numeric {
        return ip.to_string();
    }
    let find = || {
        let hosts = fs::read_to_string("/etc/hosts").unwrap_or_default();
        for line in hosts.lines() {
            let mut words = line
                .split('#')
                .next()
                .unwrap_or_default()
                .split_whitespace();
            if words.next().and_then(|it| it.parse::<IpAddr>().ok()) == Some(ip) {
                return words.next().unwrap_or_default().to_owned();
            }
        }
        // Whoever only wants a list does not wait long for the names in it.
        let question = crate::dns::Question {
            name: crate::dns::reversed(ip),
            kind: 12,
            class: 1,
            wants_recursion: true,
            wants_checking_off: false,
            wants_proofs: false,
            wants_verified: false,
            size: None,
        };
        let way = crate::dns::Way {
            by_tcp: false,
            accepts_cut_off: true,
            time: Duration::from_secs(1),
        };
        let server = crate::dns::settings().servers.first().copied();
        let reply = server.and_then(|it| crate::dns::ask((it, 53).into(), &question, &way).ok());
        let name = reply.and_then(|it| Some(it.answer.value(it.answer.parts[0].first()?)));
        name.map_or_else(|| ip.to_string(), |it| it.trim_end_matches('.').to_owned())
    };
    names.entry(ip).or_insert_with(find).clone()
}

fn show_routes(
    kernel: &Kernel,
    family: Family,
    is_numeric: bool,
    is_long: bool,
) -> Result<(), (u8, String)> {
    let cards = kernel.cards().map_err(failed("netlink"))?;
    let card = |index: Option<u32>| {
        let found = cards.iter().find(|it| Some(it.index) == index);
        found.map_or("*", |it| it.name.as_str())
    };
    let routes = kernel.routes().map_err(failed("netlink"))?;
    let routes = routes.iter().filter(|it| it.0 == family).map(|it| &it.1);
    let mut names = HashMap::new();
    if family == Family::V6 {
        println!("Kernel IPv6 routing table");
        println!("Destination                    Next Hop                   Flag Met Ref  Use If");
        for it in routes {
            let to = it
                .to
                .map_or("[::]/0".into(), |(ip, len)| format!("{ip}/{len}"));
            let to = if it.to.is_none() && is_numeric {
                "::/0".into()
            } else {
                to
            };
            let gateway = it.gateway.map_or(
                if is_numeric {
                    "::".into()
                } else {
                    "[::]".into()
                },
                |ip| ip.to_string(),
            );
            let mut flags = String::from("U");
            flags += if it.gateway.is_some() { "G" } else { "" };
            flags += if it.to.is_some_and(|it| it.1 == 128) {
                "H"
            } else {
                ""
            };
            let cost = it.cost.unwrap_or(0);
            println!(
                "{to:<30} {gateway:<26} {flags:<4} {cost:<3} {:<1} {:>6} {}",
                0,
                0,
                card(it.card)
            );
        }
        return Ok(());
    }
    println!("Kernel IP routing table");
    match is_long {
        true => println!(
            "Destination     Gateway         Genmask         Flags   MSS Window  irtt Iface"
        ),
        false => println!(
            "Destination     Gateway         Genmask         Flags Metric Ref    Use Iface"
        ),
    }
    let mut routes: Vec<_> = routes.filter(|it| !it.is_local).collect();
    routes.sort_by_key(|it| (it.to, it.cost));
    for it in routes {
        let (to, len) = it.to.unwrap_or((Ipv4Addr::UNSPECIFIED.into(), 0));
        let to = match (it.to.is_none(), is_numeric) {
            (true, false) => "default".into(),
            // Networks have names only in files that nobody writes any more.
            (_, false) if len == 32 => name_of(to, false, &mut names),
            _ => to.to_string(),
        };
        let gateway = match it.gateway {
            Some(ip) => name_of(ip, is_numeric, &mut names),
            None => "0.0.0.0".into(),
        };
        let mut flags = String::from("U");
        flags += if it.gateway.is_some() { "G" } else { "" };
        flags += if len == 32 { "H" } else { "" };
        let (name, mask, cost) = (card(it.card), mask(len).to_string(), it.cost.unwrap_or(0));
        // Long names are cut off, so that the columns stay.
        let (to, gateway) = (format!("{to:<15.15}"), format!("{gateway:<15.15}"));
        match is_long {
            true => println!(
                "{to} {gateway} {mask:<15} {flags:<5} {:5} {:<5} {:6} {name}",
                0, 0, 0
            ),
            false => println!(
                "{to} {gateway} {mask:<15} {flags:<5} {cost:<6} {:<4} {:5} {name}",
                0, 0
            ),
        }
    }
    Ok(())
}

pub fn route() -> Outcome {
    let words: Vec<String> = args::all()
        .iter()
        .map(|it| String::from_utf8_lossy(it).into_owned())
        .collect();
    let (mut is_numeric, mut is_long, mut family) = (false, false, Family::V4);
    let mut rest = Vec::new();
    let mut waiting = words.into_iter();
    while let Some(word) = waiting.next() {
        match word.as_str() {
            "--help" | "-h" => {
                print!("{ROUTE_HELP}");
                return Ok(0);
            }
            "--version" | "-V" => {
                println!("route (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            "-net" | "-host" => rest.push(word),
            "-A" => {
                let name = waiting.next().unwrap_or_default();
                family = if name == "inet6" {
                    Family::V6
                } else {
                    Family::V4
                };
            }
            "--inet6" => family = Family::V6,
            "--inet" => family = Family::V4,
            _ if word.starts_with('-') && word.len() > 1 => {
                for letter in word[1..].chars() {
                    match letter {
                        'n' => is_numeric = true,
                        'e' => is_long = true,
                        '4' => family = Family::V4,
                        '6' => family = Family::V6,
                        'v' | 'F' | 'N' | 'C' => {}
                        _ => {
                            eprintln!("route: invalid option -- '{letter}'\n{ROUTE_HELP}");
                            return Ok(3);
                        }
                    }
                }
            }
            _ => rest.push(word),
        }
    }
    let kernel = Kernel::new().map_err(failed("socket"))?;
    if rest.is_empty() {
        return show_routes(&kernel, family, is_numeric, is_long).map(|()| 0);
    }
    let is_new = match rest.remove(0).as_str() {
        "add" => true,
        "del" | "delete" => false,
        _ => {
            eprint!("{ROUTE_HELP}");
            return Ok(3);
        }
    };
    let cards = kernel.cards().map_err(failed("netlink"))?;
    let card = |name: &str| {
        let found = cards.iter().find(|it| it.name == name).map(|it| it.index);
        found.ok_or_else(|| (7, String::from("SIOCADDRT: No such device")))
    };
    let mut wanted = Route::default();
    let mut len = None;
    let mut target = None;
    let mut is_host = false;
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let mut next = || {
            words
                .next()
                .ok_or_else(|| (3, format!("{word}: a value is missing")))
        };
        match word.as_str() {
            "-net" => is_host = false,
            "-host" => is_host = true,
            "netmask" => {
                let text = next()?;
                let mask = text.parse().ok().and_then(len_of);
                len = Some(mask.ok_or_else(|| (6, format!("bogus netmask {text}")))?);
            }
            "gw" | "gateway" => wanted.gateway = Some(look_up(next()?, Some(family))?),
            "metric" => {
                let text = next()?;
                wanted.cost = Some(
                    text.parse()
                        .map_err(|_| (6, format!("{text}: bad metric")))?,
                );
            }
            "dev" | "device" => wanted.card = Some(card(next()?)?),
            "mss" | "window" | "irtt" | "mtu" => drop(next()?),
            "reject" | "mod" | "dyn" | "reinstate" => {}
            // The word before the card may be left out.
            _ if target.is_some() => wanted.card = Some(card(word)?),
            _ => target = Some(word),
        }
    }
    let Some(target) = target else {
        eprint!("{ROUTE_HELP}");
        return Ok(3);
    };
    if target != "default" {
        let (ip, bits) = target.split_once('/').unwrap_or((target, ""));
        let ip = look_up(ip, Some(family))?;
        let most = Family::of(ip).bits();
        let given = bits.parse().ok().filter(|it| *it <= most);
        if !bits.is_empty() && given.is_none() {
            return Err((6, format!("{target}: bad length of the network")));
        }
        // A network ends with zeros, if nothing says how big it is.
        let guessed = match ip {
            IpAddr::V4(ip) if !is_host && u32::from(ip).trailing_zeros() >= 8 => {
                let zeros = u32::from(ip).trailing_zeros().min(32) as u8;
                32 - zeros / 8 * 8
            }
            _ => most,
        };
        let len = len.or(given).unwrap_or(guessed);
        wanted.to = (len > 0 || !ip.is_unspecified()).then_some((ip, len));
        let is_right = match ip {
            IpAddr::V4(ip) => u32::from(ip) & !u32::from(mask(len)) == 0,
            IpAddr::V6(ip) => u128::from(ip).checked_shl(len.into()).unwrap_or(0) == 0,
        };
        if !is_right {
            return Err((6, "netmask doesn't match route address".into()));
        }
    }
    if wanted.gateway.is_none() && wanted.card.is_none() && is_new {
        return Err((7, "SIOCADDRT: No such device".into()));
    }
    if wanted.gateway.is_none() && family == Family::V4 && is_new {
        wanted.scope = NEARBY;
    }
    match is_new {
        true => kernel
            .add_route(family, &wanted, false)
            .map_err(|err| (7, format!("SIOCADDRT: {}", describe(&err))))?,
        false => {
            kernel
                .remove_route(family, &wanted)
                .map_err(|err| (7, format!("SIOCDELRT: {}", describe(&err))))?;
        }
    }
    Ok(0)
}

const ARP_HELP: &str = "\
Usage: arp [-n] [-a] [-i CARD] [ADDRESS]
Show the computers in the same network with the addresses of their cards.

  -n   numbers instead of names
  -a   another form, as on BSD
  -i   only for this card
";

const ARP: Known = Known {
    short: "anevi:H:t:Ds:d:fhV",
    long: &[
        ("all", 'a'),
        ("numeric", 'n'),
        ("verbose", 'v'),
        ("device=", 'i'),
        ("set", 's'),
        ("delete", 'd'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn arp() -> Outcome {
    let Some(found) = options(&ARP, "arp", ARP_HELP)? else {
        return Ok(0);
    };
    if found.has('s') || found.has('d') {
        return Err((255, "the list cannot be changed by hand".into()));
    }
    let kernel = Kernel::new().map_err(failed("socket"))?;
    let cards = kernel.cards().map_err(failed("netlink"))?;
    let wanted = match found.rest.first() {
        Some(name) => {
            let name = String::from_utf8_lossy(name);
            let ip = look_up(&name, Some(Family::V4)).map_err(|err| {
                eprintln!("{}", err.1);
                (255, String::new())
            })?;
            Some((name.into_owned(), ip))
        }
        None => None,
    };
    let only = found.value('i').map(String::from_utf8_lossy);
    let mut names = HashMap::new();
    let mut count = 0;
    for it in kernel.neighbors().map_err(failed("netlink"))? {
        let card = cards
            .iter()
            .find(|card| card.index == it.card)
            .map_or("", |it| &it.name);
        let is_other = wanted.as_ref().is_some_and(|wanted| wanted.1 != it.ip);
        if !it.ip.is_ipv4() || is_other || only.as_ref().is_some_and(|it| *it != card) {
            continue;
        }
        let name = name_of(it.ip, found.has('n'), &mut names);
        count += 1;
        if found.has('a') {
            let name = if name == it.ip.to_string() {
                "?"
            } else {
                &name
            };
            println!("{name} ({}) at {} [ether] on {card}", it.ip, it.mac);
            continue;
        }
        if count == 1 {
            println!(
                "Address                  HWtype  HWaddress           Flags Mask            Iface"
            );
        }
        println!(
            "{name:<23.23}  ether   {:<18}  C                     {card}",
            it.mac
        );
    }
    if let Some((name, ip)) = wanted.filter(|_| count == 0) {
        println!("{name} ({ip}) -- no entry");
        return Ok(1);
    }
    Ok(0)
}

const NETSTAT_HELP: &str = "\
Usage: netstat [-tuxln46apecWN]
       netstat -r|-i|-s
Show the sockets: those that are connected, unless an option says otherwise.

  -a, --all        all sockets
  -l, --listening  only those that wait for others
  -t, --tcp        only TCP
  -u, --udp        only UDP
  -x, --unix       only those between programs on this computer
  -4, -6           only IPv4, or only IPv6
  -n, --numeric    numbers instead of names
  -p, --programs   the programs that have them open
  -e, --extend     also the user
  -W, --wide       whole addresses
  -c, --continuous again each second
  -r, --route      where packets go
  -i, --interfaces the network cards
  -s, --statistics how much there was of everything
";

const NETSTAT: Known = Known {
    short: "atulxwn46pecWrisgovNFCA:hVSU",
    long: &[
        ("all", 'a'),
        ("tcp", 't'),
        ("udp", 'u'),
        ("unix", 'x'),
        ("raw", 'w'),
        ("listening", 'l'),
        ("numeric", 'n'),
        ("numeric-hosts", '\u{3}'),
        ("numeric-ports", '\u{4}'),
        ("numeric-users", 'N'),
        ("programs", 'p'),
        ("extend", 'e'),
        ("continuous", 'c'),
        ("wide", 'W'),
        ("route", 'r'),
        ("interfaces", 'i'),
        ("statistics", 's'),
        ("timers", 'o'),
        ("verbose", 'v'),
        ("inet", '4'),
        ("inet6", '6'),
        ("protocol=", 'A'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

fn state_name(socket: &Socket) -> &'static str {
    match socket.state {
        "ESTAB" => "ESTABLISHED",
        "SYN-SENT" => "SYN_SENT",
        "SYN-RECV" => "SYN_RECV",
        "FIN-WAIT-1" => "FIN_WAIT1",
        "FIN-WAIT-2" => "FIN_WAIT2",
        "TIME-WAIT" => "TIME_WAIT",
        "CLOSE-WAIT" => "CLOSE_WAIT",
        "LAST-ACK" => "LAST_ACK",
        "UNCONN" if socket.kind == "udp" => "",
        "UNCONN" => "CLOSE",
        other => other,
    }
}

pub fn netstat() -> Outcome {
    let Some(found) = options(&NETSTAT, "netstat", NETSTAT_HELP)? else {
        return Ok(0);
    };
    let has = |letter| found.has(letter);
    let family = found
        .value('A')
        .map(|it| String::from_utf8_lossy(it).into_owned());
    let is_family = |name: &str| {
        family
            .as_ref()
            .is_some_and(|it| it.split(',').any(|it| it == name))
    };
    let is_v6 = has('6') || is_family("inet6");
    if has('r') {
        let kernel = Kernel::new().map_err(failed("socket"))?;
        let family = if is_v6 { Family::V6 } else { Family::V4 };
        return show_routes(&kernel, family, has('n') || has('\u{3}'), true).map(|()| 0);
    }
    if has('i') {
        let kernel = Kernel::new().map_err(failed("socket"))?;
        let mut cards = kernel.cards().map_err(failed("netlink"))?;
        cards.retain(|it| has('a') || it.is_up());
        cards.sort_by(|a, b| a.name.cmp(&b.name));
        println!("Kernel Interface table");
        list_cards(&cards, "Iface       ");
        return Ok(0);
    }
    if has('s') {
        return statistics();
    }
    let is_v4 = has('4') || is_family("inet");
    let has_kind = has('t') || has('u') || has('x') || has('w');
    let with_unix =
        has('x') || is_family("unix") || !(has_kind || is_v4 || is_v6 || family.is_some());
    let with_inet =
        !has_kind && !is_family("unix") || has('t') || has('u') || has('w') || is_v4 || is_v6;
    let what = match (has('a'), has('l')) {
        (true, _) => "servers and established",
        (_, true) => "only servers",
        _ => "w/o servers",
    };
    let services = sockets::services();
    let mut names = HashMap::new();
    loop {
        let owners = if has('p') {
            sockets::owners()
        } else {
            HashMap::new()
        };
        let program = |number: u64| {
            let owner = owners.get(&number).and_then(|it| it.first());
            owner.map_or("-".into(), |(name, pid, _)| format!("{pid}/{name}"))
        };
        if has('p') && !owners.is_empty() && !is_root() {
            eprintln!(
                "(Not all processes could be identified, non-owned process info\n will not be shown, you would have to be root to see it all.)"
            );
        }
        if with_inet {
            println!("Active Internet connections ({what})");
            let extended = if has('e') {
                " User       Inode     "
            } else {
                ""
            };
            let programs = if has('p') {
                " PID/Program name    "
            } else {
                ""
            };
            println!(
                "Proto Recv-Q Send-Q Local Address           Foreign Address         State      {extended}{programs}"
            );
            let mut all = sockets::all();
            // TCP comes first, and IPv4 before IPv6.
            all.sort_by_key(|it| (it.kind != "tcp", it.local.is_ipv6()));
            for it in &all {
                let is_waiting = matches!(it.state, "LISTEN" | "UNCONN");
                let is_wanted = (has('a') || is_waiting == has('l'))
                    && (!has_kind || it.kind == "tcp" && has('t') || it.kind == "udp" && has('u'))
                    && (is_v4 == is_v6 || it.local.is_ipv6() == is_v6);
                if !is_wanted {
                    continue;
                }
                let mut place = |address: SocketAddr| {
                    let ip = match address.ip() {
                        ip if ip.is_unspecified() => {
                            match ip.is_ipv6() && !(has('n') || has('\u{3}')) {
                                true => "[::]".into(),
                                false => ip.to_string(),
                            }
                        }
                        ip => name_of(ip, has('n') || has('\u{3}'), &mut names),
                    };
                    let service = services.get(&(address.port(), it.kind.to_owned()));
                    let port = match service {
                        _ if address.port() == 0 => "*".into(),
                        Some(name) if !(has('n') || has('\u{4}')) => name.clone(),
                        _ => address.port().to_string(),
                    };
                    let most = 23usize.saturating_sub(port.len() + 1);
                    let ip = if has('W') {
                        ip
                    } else {
                        ip.chars().take(most).collect()
                    };
                    format!("{ip}:{port}")
                };
                let kind = format!("{}{}", it.kind, if it.local.is_ipv6() { "6" } else { "" });
                let mut line = format!(
                    "{kind:<5} {:6} {:6} {:<23} {:<23} {:<11}",
                    it.received,
                    it.sent,
                    place(it.local),
                    place(it.remote),
                    state_name(it)
                );
                if has('e') {
                    line += &format!(" {:<10} {:<10}", it.user, it.number);
                }
                if has('p') {
                    line += &format!(" {:<20.20}", program(it.number));
                }
                println!("{line}");
            }
        }
        if with_unix {
            println!("Active UNIX domain sockets ({what})");
            let programs = if has('p') {
                "PID/Program name     "
            } else {
                ""
            };
            println!("Proto RefCnt Flags       Type       State         I-Node   {programs}Path");
            for it in sockets::local() {
                if !(has('a') || it.is_connected != has('l'))
                    || (has('l') && !has('a') && !it.is_listening)
                {
                    continue;
                }
                let flags = if it.is_listening { "[ ACC ]" } else { "[ ]" };
                let state = match (it.is_listening, it.is_connected) {
                    (true, _) => "LISTENING",
                    (_, true) => "CONNECTED",
                    _ => "",
                };
                let program = if has('p') {
                    format!("{:<20.20} ", program(it.number))
                } else {
                    String::new()
                };
                println!(
                    "unix  {:<6} {flags:<11} {:<10} {state:<13} {:<8} {program}{}",
                    it.users,
                    it.kind.to_uppercase(),
                    it.number,
                    it.place
                );
            }
        }
        if !has('c') {
            return Ok(0);
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn is_root() -> bool {
    // SAFETY: this only asks for a number.
    unsafe { libc::geteuid() == 0 }
}

/// How much there was of everything, in the words that belong to the names in `/proc/net/snmp`.
fn statistics() -> Outcome {
    const WORDS: [(&str, &str, &str); 27] = [
        ("Ip", "Forwarding", "Forwarding: %"),
        ("Ip", "InReceives", "% total packets received"),
        ("Ip", "ForwDatagrams", "% forwarded"),
        ("Ip", "InDiscards", "% incoming packets discarded"),
        ("Ip", "InDelivers", "% incoming packets delivered"),
        ("Ip", "OutRequests", "% requests sent out"),
        ("Ip", "OutDiscards", "% outgoing packets dropped"),
        ("Icmp", "InMsgs", "% ICMP messages received"),
        ("Icmp", "InErrors", "% input ICMP message failed"),
        ("Icmp", "OutMsgs", "% ICMP messages sent"),
        ("Icmp", "OutErrors", "% ICMP messages failed"),
        ("Tcp", "ActiveOpens", "% active connection openings"),
        ("Tcp", "PassiveOpens", "% passive connection openings"),
        ("Tcp", "AttemptFails", "% failed connection attempts"),
        ("Tcp", "EstabResets", "% connection resets received"),
        ("Tcp", "CurrEstab", "% connections established"),
        ("Tcp", "InSegs", "% segments received"),
        ("Tcp", "OutSegs", "% segments sent out"),
        ("Tcp", "RetransSegs", "% segments retransmitted"),
        ("Tcp", "InErrs", "% bad segments received"),
        ("Tcp", "OutRsts", "% resets sent"),
        ("Udp", "InDatagrams", "% packets received"),
        ("Udp", "NoPorts", "% packets to unknown port received"),
        ("Udp", "InErrors", "% packet receive errors"),
        ("Udp", "RcvbufErrors", "% receive buffer errors"),
        ("Udp", "SndbufErrors", "% send buffer errors"),
        ("Udp", "OutDatagrams", "% packets sent"),
    ];
    let text = fs::read_to_string("/proc/net/snmp")
        .map_err(|err| (1, format!("/proc/net/snmp: {}", describe(&err))))?;
    let lines: Vec<&str> = text.lines().collect();
    for pair in lines.chunks_exact(2) {
        let (Some((kind, names)), Some((_, values))) =
            (pair[0].split_once(':'), pair[1].split_once(':'))
        else {
            continue;
        };
        println!("{kind}:");
        for (name, value) in names.split_whitespace().zip(values.split_whitespace()) {
            if let Some(it) = WORDS.iter().find(|it| it.0 == kind && it.1 == name) {
                println!("    {}", it.2.replace('%', value));
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks() {
        for len in 0..=32 {
            assert_eq!(len_of(mask(len)), Some(len));
        }
        assert_eq!(mask(20), Ipv4Addr::new(255, 255, 240, 0));
        assert_eq!(len_of(Ipv4Addr::new(255, 0, 255, 0)), None);
    }
}
