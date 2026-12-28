//! How much there was of everything, for `/proc/net/snmp` and `/proc/net/snmp6`.

use alloc::{format, string::String};
use core::{
    fmt::Write,
    sync::atomic::{AtomicU64, Ordering},
};

use super::packet::{Content, Packet};

pub struct Counter(AtomicU64);

impl Counter {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub fn note(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// What is counted for each of the two kinds of addresses.
pub struct Kind {
    received: Counter,
    pub broken: Counter,
    sent: Counter,
    pub lost: Counter,
    icmp_received: Counter,
    icmp_sent: Counter,
    udp_received: Counter,
    pub no_port: Counter,
    pub no_room: Counter,
    udp_sent: Counter,
}

impl Kind {
    const fn new() -> Self {
        Self {
            received: Counter::new(),
            broken: Counter::new(),
            sent: Counter::new(),
            lost: Counter::new(),
            icmp_received: Counter::new(),
            icmp_sent: Counter::new(),
            udp_received: Counter::new(),
            no_port: Counter::new(),
            no_room: Counter::new(),
            udp_sent: Counter::new(),
        }
    }
}

pub struct Tcp {
    pub opened: Counter,
    pub accepted: Counter,
    /// Connections that ended before they began.
    pub failed: Counter,
    /// Those that the other end broke off.
    pub reset: Counter,
    pub resent: Counter,
    received: Counter,
    sent: Counter,
    resets_sent: Counter,
}

static V4: Kind = Kind::new();
static V6: Kind = Kind::new();
pub static TCP: Tcp = Tcp {
    opened: Counter::new(),
    accepted: Counter::new(),
    failed: Counter::new(),
    reset: Counter::new(),
    resent: Counter::new(),
    received: Counter::new(),
    sent: Counter::new(),
    resets_sent: Counter::new(),
};

pub fn of(is_v6: bool) -> &'static Kind {
    if is_v6 { &V6 } else { &V4 }
}

pub fn note_received(packet: &Packet) {
    let kind = of(packet.to.is_v6());
    kind.received.note();
    match &packet.content {
        Content::Icmp(_) => kind.icmp_received.note(),
        Content::Tcp(_) => TCP.received.note(),
        Content::Udp { .. } => kind.udp_received.note(),
    }
}

pub fn note_sent(packet: &Packet) {
    let kind = of(packet.to.is_v6());
    kind.sent.note();
    match &packet.content {
        Content::Icmp(_) => kind.icmp_sent.note(),
        Content::Tcp(segment) => {
            TCP.sent.note();
            if segment.is_reset {
                TCP.resets_sent.note();
            }
        }
        Content::Udp { .. } => kind.udp_sent.note(),
    }
}

/// Messages that programs got, or will get.
fn delivered(kind: &Kind) -> u64 {
    let lost = kind.no_port.get().saturating_add(kind.no_room.get());
    kind.udp_received.get().saturating_sub(lost)
}

/// `established` is how many connections of TCP there are now.
pub fn v4(established: usize) -> String {
    let ip = &V4;
    let received = ip.received.get().saturating_add(ip.broken.get());
    let mut text = String::new();
    let mut add = |kind: &str, values: &[(&str, i64)]| {
        let names = values
            .iter()
            .fold(String::new(), |all, it| all + " " + it.0);
        let _ = write!(text, "{kind}:{names}\n{kind}:");
        for (_, value) in values {
            let _ = write!(text, " {value}");
        }
        text.push('\n');
    };
    let number = |counter: &Counter| counter.get() as i64;
    add(
        "Ip",
        &[
            // 2 says that packets for others are not passed on.
            ("Forwarding", 2),
            ("DefaultTTL", 64),
            ("InReceives", received as i64),
            ("InHdrErrors", number(&ip.broken)),
            ("ForwDatagrams", 0),
            ("InDiscards", 0),
            ("InDelivers", number(&ip.received)),
            ("OutRequests", number(&ip.sent)),
            ("OutDiscards", 0),
            ("OutNoRoutes", number(&ip.lost)),
        ],
    );
    add(
        "Icmp",
        &[
            ("InMsgs", number(&ip.icmp_received)),
            ("InErrors", 0),
            ("OutMsgs", number(&ip.icmp_sent)),
            ("OutErrors", 0),
        ],
    );
    add(
        "Tcp",
        &[
            ("RtoAlgorithm", 1),
            ("RtoMin", 200),
            ("RtoMax", 120_000),
            ("MaxConn", -1),
            ("ActiveOpens", number(&TCP.opened)),
            ("PassiveOpens", number(&TCP.accepted)),
            ("AttemptFails", number(&TCP.failed)),
            ("EstabResets", number(&TCP.reset)),
            ("CurrEstab", established as i64),
            ("InSegs", number(&TCP.received)),
            ("OutSegs", number(&TCP.sent)),
            ("RetransSegs", number(&TCP.resent)),
            ("InErrs", 0),
            ("OutRsts", number(&TCP.resets_sent)),
        ],
    );
    add(
        "Udp",
        &[
            ("InDatagrams", delivered(ip) as i64),
            ("NoPorts", number(&ip.no_port)),
            ("InErrors", number(&ip.no_room)),
            ("OutDatagrams", number(&ip.udp_sent)),
            ("RcvbufErrors", number(&ip.no_room)),
            ("SndbufErrors", 0),
        ],
    );
    text
}

pub fn v6() -> String {
    let ip = &V6;
    let values = [
        (
            "Ip6InReceives",
            ip.received.get().saturating_add(ip.broken.get()),
        ),
        ("Ip6InHdrErrors", ip.broken.get()),
        ("Ip6InDelivers", ip.received.get()),
        ("Ip6OutRequests", ip.sent.get()),
        ("Ip6OutNoRoutes", ip.lost.get()),
        ("Icmp6InMsgs", ip.icmp_received.get()),
        ("Icmp6OutMsgs", ip.icmp_sent.get()),
        ("Udp6InDatagrams", delivered(ip)),
        ("Udp6NoPorts", ip.no_port.get()),
        ("Udp6InErrors", ip.no_room.get()),
        ("Udp6OutDatagrams", ip.udp_sent.get()),
        ("Udp6RcvbufErrors", ip.no_room.get()),
    ];
    let line = |(name, value)| format!("{name:<32}\t{value}\n");
    values.into_iter().map(line).collect()
}
