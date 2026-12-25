//! What `ip` prints, in the formats of iproute2.

use std::{fs, net::Ipv4Addr};

use serde_json::{Value, json};

use crate::cards::{Card, IS_RUNNING, broadcast, network};

/// How to print.
#[derive(Clone, Copy, Default)]
pub struct Style {
    pub is_json: bool,
    pub is_pretty: bool,
    pub is_brief: bool,
    /// Each thing in one line.
    pub is_short: bool,
    pub has_numbers: bool,
}

impl Style {
    pub fn print(self, value: &Value) {
        if self.is_pretty {
            println!(
                "{}",
                serde_json::to_string_pretty(value).unwrap_or_default()
            );
        } else {
            println!("{value}");
        }
    }

    /// The lines of one thing.
    fn print_lines(self, lines: &[String]) {
        println!("{}", lines.join(if self.is_short { "\\" } else { "\n" }));
    }
}

fn flags(card: &Card) -> Vec<&'static str> {
    let is_running = card.flags & IS_RUNNING != 0;
    let names = [
        ("NO-CARRIER", card.is_up() && !is_running),
        ("LOOPBACK", card.is_loopback()),
        ("BROADCAST", !card.is_loopback()),
        ("MULTICAST", !card.is_loopback()),
        ("UP", card.is_up()),
        ("LOWER_UP", card.is_up() && is_running),
    ];
    let set = names.into_iter().filter(|(_, is_set)| *is_set);
    set.map(|(name, _)| name).collect()
}

fn state(card: &Card) -> &'static str {
    match (
        card.is_loopback(),
        card.is_up() && card.flags & IS_RUNNING != 0,
    ) {
        (true, _) => "UNKNOWN",
        (_, true) => "UP",
        _ => "DOWN",
    }
}

fn queue(card: &Card) -> &'static str {
    if card.is_loopback() {
        "noqueue"
    } else {
        "fifo"
    }
}

/// What kind of card it is, and the address of all of them there.
fn hardware(card: &Card) -> (&'static str, &'static str) {
    match card.is_loopback() {
        true => ("loopback", "00:00:00:00:00:00"),
        false => ("ether", "ff:ff:ff:ff:ff:ff"),
    }
}

fn scope(card: &Card) -> &'static str {
    if card.is_loopback() { "host" } else { "global" }
}

fn head(card: &Card, more: &str) -> String {
    format!(
        "{}: {}: <{}> mtu {} qdisc {} state {} {more}group default qlen 1000",
        card.index,
        card.name,
        flags(card).join(","),
        card.mtu,
        queue(card),
        state(card)
    )
}

fn to_json(card: &Card, style: Style) -> Value {
    let (kind, everybody) = hardware(card);
    let mut value = json!({
        "ifindex": card.index,
        "ifname": card.name,
        "flags": flags(card),
        "mtu": card.mtu,
        "qdisc": queue(card),
        "operstate": state(card),
        "group": "default",
        "txqlen": 1000,
        "link_type": kind,
        "address": card.mac,
        "broadcast": everybody,
    });
    if style.has_numbers {
        let [in_bytes, in_packets, out_bytes, out_packets] = card.traffic;
        value["stats64"] = json!({
            "rx": {"bytes": in_bytes, "packets": in_packets, "errors": 0, "dropped": 0},
            "tx": {"bytes": out_bytes, "packets": out_packets, "errors": 0, "dropped": 0},
        });
    }
    value
}

fn numbers(card: &Card) -> [String; 4] {
    let [in_bytes, in_packets, out_bytes, out_packets] = card.traffic;
    let line =
        |bytes, packets| format!("    {bytes:<10} {packets:<8} 0       0       0       0       ");
    [
        "    RX:  bytes packets errors dropped  missed   mcast           ".into(),
        line(in_bytes, in_packets),
        "    TX:  bytes packets errors dropped carrier collsns           ".into(),
        line(out_bytes, out_packets),
    ]
}

pub fn links(cards: &[Card], style: Style) {
    if style.is_json {
        let mut list = Vec::new();
        for card in cards {
            let mut value = to_json(card, style);
            value["linkmode"] = "DEFAULT".into();
            list.push(value);
        }
        return style.print(&Value::Array(list));
    }
    for card in cards {
        if style.is_brief {
            let (name, state, mac) = (&card.name, state(card), &card.mac);
            println!("{name:<16} {state:<14} {mac} <{}> ", flags(card).join(","));
            continue;
        }
        let (kind, everybody) = hardware(card);
        let mut lines = vec![
            head(card, "mode DEFAULT "),
            format!("    link/{kind} {} brd {everybody}", card.mac),
        ];
        if style.has_numbers {
            lines.extend(numbers(card));
        }
        style.print_lines(&lines);
    }
}

pub fn addresses(cards: &[Card], style: Style) {
    if style.is_json {
        let mut list = Vec::new();
        for card in cards {
            let mut value = to_json(card, style);
            let info = card.address.map(|(ip, len)| {
                let mut info = json!({"family": "inet", "local": ip.to_string(), "prefixlen": len});
                if !card.is_loopback() {
                    info["broadcast"] = broadcast(ip, len).to_string().into();
                }
                info["scope"] = scope(card).into();
                if card.is_automatic {
                    info["dynamic"] = true.into();
                }
                info["label"] = card.name.clone().into();
                info["valid_life_time"] = u32::MAX.into();
                info["preferred_life_time"] = u32::MAX.into();
                info
            });
            value["addr_info"] = info.into_iter().collect();
            list.push(value);
        }
        return style.print(&Value::Array(list));
    }
    for card in cards {
        if style.is_brief {
            let ip = card.address.map(|(ip, len)| format!("{ip}/{len} "));
            let (name, state) = (&card.name, state(card));
            println!("{name:<16} {state:<14} {}", ip.unwrap_or_default());
            continue;
        }
        let address = card.address.map(|(ip, len)| {
            let everybody = match card.is_loopback() {
                true => String::new(),
                false => format!(" brd {}", broadcast(ip, len)),
            };
            let origin = if card.is_automatic { " dynamic" } else { "" };
            let (scope, name) = (scope(card), &card.name);
            [
                format!("inet {ip}/{len}{everybody} scope {scope}{origin} {name}"),
                "       valid_lft forever preferred_lft forever".into(),
            ]
        });
        if style.is_short {
            // Only what has an address, with its card in front.
            if let Some([address, rest]) = address {
                println!("{}: {}    {address}\\{rest}", card.index, card.name);
            }
            continue;
        }
        let (kind, everybody) = hardware(card);
        let mut lines = vec![
            head(card, ""),
            format!("    link/{kind} {} brd {everybody}", card.mac),
        ];
        if style.has_numbers {
            lines.extend(numbers(card));
        }
        if let Some([address, rest]) = address {
            lines.extend([format!("    {address}"), rest]);
        }
        style.print_lines(&lines);
    }
}

/// The routes, in the order in which they are used. The kernel makes them from the addresses.
pub fn routes(cards: &[Card], style: Style) {
    let mut list = Vec::new();
    let used = || {
        cards
            .iter()
            .filter(|card| card.is_up() && !card.is_loopback())
    };
    let origin = |card: &Card, own| if card.is_automatic { "dhcp" } else { own };
    for card in used() {
        let (Some((ip, _)), Some(gateway)) = (card.address, card.gateway) else {
            continue;
        };
        let protocol = origin(card, "static");
        list.push((
            format!(
                "default via {gateway} dev {} proto {protocol} src {ip} ",
                card.name
            ),
            json!({
                "dst": "default", "gateway": gateway.to_string(), "dev": card.name,
                "protocol": protocol, "prefsrc": ip.to_string(), "flags": [],
            }),
        ));
    }
    for card in used() {
        let Some((ip, len)) = card.address else {
            continue;
        };
        let to = format!("{}/{len}", network(ip, len));
        let is_down = card.flags & IS_RUNNING == 0;
        let end = if is_down { "linkdown " } else { "" };
        list.push((
            format!(
                "{to} dev {} proto kernel scope link src {ip} {end}",
                card.name
            ),
            json!({
                "dst": to, "dev": card.name, "protocol": "kernel", "scope": "link",
                "prefsrc": ip.to_string(),
                "flags": if is_down { vec!["linkdown"] } else { Vec::new() },
            }),
        ));
    }
    if style.is_json {
        return style.print(&list.into_iter().map(|(_, value)| value).collect());
    }
    list.iter().for_each(|(line, _)| println!("{line}"));
}

/// Which way packets to an address take. Returns whether there is one.
pub fn route_to(all: &[Card], to: Ipv4Addr, style: Style) -> bool {
    let is_own = |card: &&Card| {
        card.address.is_some_and(|(ip, _)| ip == to) || card.is_loopback() && to.is_loopback()
    };
    let user =
        fs::metadata("/proc/self").map_or(0, |meta| std::os::unix::fs::MetadataExt::uid(&meta));
    let has_cable = |card: &&Card| card.flags & IS_RUNNING != 0;
    let mut cards: Vec<&Card> = all.iter().filter(|card| !card.is_loopback()).collect();
    cards.sort_by_key(|card| !has_cable(card));
    let (kind, gateway, card, from) = if all.iter().any(|card| is_own(&card)) {
        ("local ", None, "lo", Some(to))
    } else {
        let near = cards.iter().find(|card| card.is_near(to));
        let found = near.or_else(|| {
            let mut cards = cards.iter();
            cards.find(|card| card.gateway.is_some() && card.is_up())
        });
        let Some(card) = found else {
            return false;
        };
        let gateway = card.gateway.filter(|_| near.is_none());
        ("", gateway, &*card.name, card.address.map(|(ip, _)| ip))
    };
    let from = from.unwrap_or(to);
    if style.is_json {
        let mut value = json!({"dst": to.to_string(), "dev": card, "prefsrc": from.to_string(),
            "flags": [], "uid": user, "cache": []});
        if let Some(gateway) = gateway {
            value["gateway"] = gateway.to_string().into();
        }
        if !kind.is_empty() {
            value["type"] = "local".into();
        }
        style.print(&json!([value]));
        return true;
    }
    let way = gateway
        .map(|gateway| format!("via {gateway} "))
        .unwrap_or_default();
    println!("{kind}{to} {way}dev {card} src {from} uid {user} \n    cache ");
    true
}

pub fn neighbors(only: Option<&str>, style: Style) {
    let text = fs::read_to_string("/proc/net/arp").unwrap_or_default();
    let mut list = Vec::new();
    for line in text.lines().skip(1) {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [ip, _, _, mac, _, card] = fields[..] else {
            continue;
        };
        if only.is_some_and(|only| only != card) {
            continue;
        }
        list.push((
            format!("{ip} dev {card} lladdr {mac} REACHABLE "),
            json!({"dst": ip, "dev": card, "lladdr": mac, "state": ["REACHABLE"]}),
        ));
    }
    if style.is_json {
        return style.print(&list.into_iter().map(|(_, value)| value).collect());
    }
    list.iter().for_each(|(line, _)| println!("{line}"));
}
