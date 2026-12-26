//! What `ip` prints, in the formats of iproute2.

use std::{fs, net::IpAddr, os::unix::fs::MetadataExt};

use serde_json::{Value, json};

use ristux_programs::cards::{
    Address, Card, DEPRECATED, FAILED, FOREVER, Family, NEARBY, Neighbor, PERMANENT, Route,
    TENTATIVE, THIS_COMPUTER,
};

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
    fn print(self, value: &Value) {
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

    /// One line for each thing.
    fn print_list(self, list: Vec<(String, Value)>) {
        if self.is_json {
            return self.print(&list.into_iter().map(|(_, value)| value).collect());
        }
        list.iter().for_each(|(line, _)| println!("{line}"));
    }
}

fn flags(card: &Card) -> Vec<&'static str> {
    let names = [
        ("NO-CARRIER", card.is_up() && !card.has_link()),
        ("LOOPBACK", card.is_loopback()),
        ("BROADCAST", !card.is_loopback()),
        ("MULTICAST", !card.is_loopback()),
        ("UP", card.is_up()),
        ("LOWER_UP", card.is_up() && card.has_link()),
    ];
    let set = names.into_iter().filter(|(_, is_set)| *is_set);
    set.map(|(name, _)| name).collect()
}

fn state(card: &Card) -> &'static str {
    match (card.is_loopback(), card.is_up() && card.has_link()) {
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

pub fn scope(number: u8) -> &'static str {
    match number {
        NEARBY => "link",
        THIS_COMPUTER => "host",
        _ => "global",
    }
}

/// Who has made a route.
fn origin(number: u8) -> &'static str {
    match number {
        2 => "kernel",
        3 => "boot",
        4 => "static",
        9 => "ra",
        16 => "dhcp",
        _ => "unspec",
    }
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

/// What is special about an address, in the order of iproute2.
fn marks(address: &Address) -> Vec<&'static str> {
    let has = |flag| address.flags & flag != 0;
    let names = [
        ("dadfailed", has(FAILED)),
        ("deprecated", has(DEPRECATED)),
        ("tentative", has(TENTATIVE)),
        ("dynamic", !has(PERMANENT)),
    ];
    let set = names.into_iter().filter(|(_, is_set)| *is_set);
    set.map(|(name, _)| name).collect()
}

fn address_to_json(card: &Card, address: &Address) -> Value {
    let family = Family::of(address.ip);
    let mut info = json!({
        "family": family.name(),
        "local": address.ip.to_string(),
        "prefixlen": address.len,
        "scope": scope(address.scope),
        "valid_life_time": address.valid,
        "preferred_life_time": address.preferred,
    });
    if let Some(everybody) = address.everybody {
        info["broadcast"] = everybody.to_string().into();
    }
    if family == Family::V4 {
        info["label"] = card.name.clone().into();
    }
    for mark in marks(address) {
        info[mark] = true.into();
    }
    info
}

fn address_lines(card: &Card, address: &Address) -> [String; 2] {
    let family = Family::of(address.ip);
    let everybody = address.everybody.map(|ip| format!(" brd {ip}"));
    let mut line = format!(
        "{} {}/{}{} scope {} ",
        family.name(),
        address.ip,
        address.len,
        everybody.unwrap_or_default(),
        scope(address.scope)
    );
    for mark in marks(address) {
        line += mark;
        line.push(' ');
    }
    if family == Family::V4 {
        line += &card.name;
    }
    let time = |seconds| match seconds {
        FOREVER => "forever".to_owned(),
        seconds => format!("{seconds}sec"),
    };
    let (valid, preferred) = (time(address.valid), time(address.preferred));
    [
        line,
        format!("       valid_lft {valid} preferred_lft {preferred}"),
    ]
}

/// The cards with their addresses. Without `has_links`, it is only about the addresses.
pub fn addresses(cards: &[Card], style: Style, has_links: bool) {
    if style.is_json {
        let mut list = Vec::new();
        for card in cards {
            let mut value = to_json(card, style);
            let info = card.addresses.iter();
            value["addr_info"] = info.map(|address| address_to_json(card, address)).collect();
            list.push(value);
        }
        return style.print(&Value::Array(list));
    }
    for card in cards {
        if style.is_brief {
            print!("{:<16} {:<14} ", card.name, state(card));
            for address in &card.addresses {
                print!("{}/{} ", address.ip, address.len);
            }
            println!();
            continue;
        }
        let addresses = card.addresses.iter();
        let addresses = addresses.map(|address| address_lines(card, address));
        if style.is_short {
            // Only the addresses, with their card in front.
            for [address, rest] in addresses {
                println!("{}: {}    {address}\\{rest}", card.index, card.name);
            }
            continue;
        }
        let mut lines = vec![head(card, "")];
        if has_links {
            let (kind, everybody) = hardware(card);
            lines.push(format!("    link/{kind} {} brd {everybody}", card.mac));
        }
        if style.has_numbers {
            lines.extend(numbers(card));
        }
        lines.extend(addresses.flat_map(|[address, rest]| [format!("    {address}"), rest]));
        style.print_lines(&lines);
    }
}

fn name_of(cards: &[Card], index: Option<u32>) -> &str {
    let card = cards.iter().find(|card| Some(card.index) == index);
    card.map_or("?", |card| &card.name)
}

/// Where a route leads, as text.
pub fn goal(route: &Route) -> String {
    match route.to {
        None => "default".into(),
        Some((ip, len)) if len == Family::of(ip).bits() => ip.to_string(),
        Some((ip, len)) => format!("{ip}/{len}"),
    }
}

pub fn routes(cards: &[Card], routes: &[(Family, Route)], style: Style) {
    let list = routes.iter().map(|(family, route)| {
        let (to, card) = (goal(route), name_of(cards, route.card));
        let mut line = format!("{to} ");
        let mut value = json!({"dst": to, "dev": card, "flags": []});
        let mut add = |name: &str, key: &str, text: String| {
            line += &format!("{name} {text} ");
            value[key] = text.into();
        };
        if let Some(gateway) = route.gateway {
            add("via", "gateway", gateway.to_string());
        }
        add("dev", "dev", card.into());
        if origin(route.origin) != "boot" {
            add("proto", "protocol", origin(route.origin).into());
        }
        if route.scope != 0 {
            add("scope", "scope", scope(route.scope).into());
        }
        if let Some(source) = route.source {
            add("src", "prefsrc", source.to_string());
        }
        if let Some(cost) = route.cost {
            line += &format!("metric {cost} ");
            value["metric"] = cost.into();
        }
        let mut cards = cards.iter();
        if cards.any(|card| Some(card.index) == route.card && !card.has_link()) {
            line += "linkdown ";
            value["flags"] = json!(["linkdown"]);
        }
        if *family == Family::V6 {
            line += "pref medium";
            value["pref"] = "medium".into();
        }
        (line, value)
    });
    style.print_list(list.collect());
}

/// Which way packets to an address take.
pub fn route_to(cards: &[Card], to: IpAddr, route: &Route, style: Style) {
    let user = fs::metadata("/proc/self").map_or(0, |meta| meta.uid());
    let card = name_of(cards, route.card);
    let is_v6 = to.is_ipv6();
    let from = route.source.unwrap_or(to);
    if style.is_json {
        let mut value = json!({"dst": to.to_string(), "dev": card, "prefsrc": from.to_string(),
            "flags": [], "uid": user, "cache": []});
        if let Some(gateway) = route.gateway {
            value["gateway"] = gateway.to_string().into();
        }
        if route.is_local {
            value["type"] = "local".into();
        }
        return style.print(&json!([value]));
    }
    let kind = if route.is_local { "local " } else { "" };
    // IPv6 can also have routes that depend on who sends something.
    let anybody = if is_v6 { "from :: " } else { "" };
    let way = route.gateway.map(|gateway| format!("via {gateway} "));
    let way = way.unwrap_or_default();
    let end = if is_v6 {
        "pref medium".into()
    } else {
        format!("uid {user} \n    cache ")
    };
    println!("{kind}{to} {anybody}{way}dev {card} src {from} {end}");
}

pub fn neighbors(cards: &[Card], neighbors: &[Neighbor], style: Style) {
    let list = neighbors.iter().map(|Neighbor { ip, card, mac }| {
        let card = name_of(cards, Some(*card));
        (
            format!("{ip} dev {card} lladdr {mac} REACHABLE "),
            json!({"dst": ip.to_string(), "dev": card, "lladdr": mac, "state": ["REACHABLE"]}),
        )
    });
    style.print_list(list.collect());
}
