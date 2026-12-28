//! Asks the network for an address (RFC 2131), and keeps it.
//!
//! This only decides what to send and when. The caller has the clock and the card.

use alloc::vec::Vec;

use super::{MacAddr, address::Ipv4Addr};

pub const CLIENT_PORT: u16 = 68;
pub const SERVER_PORT: u16 = 67;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const DECLINE: u8 = 4;
const ACCEPTED: u8 = 5;
const REFUSED: u8 = 6;

const OPTION_MASK: u8 = 1;
const OPTION_ROUTER: u8 = 3;
const OPTION_NAMES: u8 = 6;
const OPTION_HOST_NAME: u8 = 12;
const OPTION_ADDRESS: u8 = 50;
const OPTION_LEASE: u8 = 51;
const OPTION_KIND: u8 = 53;
const OPTION_SERVER: u8 = 54;
const OPTION_WANTED: u8 = 55;
const OPTION_CLIENT: u8 = 61;
const OPTION_END: u8 = 255;

const HEADER: usize = 240;
const MAGIC: [u8; 4] = [99, 130, 83, 99];

/// Times in milliseconds.
const FIRST_PAUSE: u64 = 1000;
const MAX_PAUSE: u64 = 60_000;
const REQUEST_ATTEMPTS: u32 = 4;
/// How long somebody else has time to say that an address is taken.
const PROBE_TIME: u64 = 500;
const DECLINE_PAUSE: u64 = 10_000;
const DEFAULT_LEASE: u64 = 3600;

/// What this computer needs to know to use a network.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings {
    pub ip: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
    /// The computers that look up names.
    pub names: [Option<Ipv4Addr>; 3],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Lease {
    settings: Settings,
    server: Ipv4Addr,
    /// In milliseconds, or nothing if it never ends.
    length: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    /// Without a cable, or before the start.
    Idle,
    Searching {
        attempts: u32,
    },
    Requesting {
        offer: Lease,
        attempts: u32,
    },
    /// Waits whether somebody else has the address.
    Probing {
        lease: Lease,
    },
    Bound {
        lease: Lease,
        since: u64,
    },
}

/// What the caller has to do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// Send this message from an address to another one.
    Send(Ipv4Addr, Ipv4Addr, Vec<u8>),
    /// Ask whether somebody has this address.
    Probe(Ipv4Addr),
    /// Use these settings, or none.
    Configure(Option<Settings>),
}

pub struct Client {
    state: State,
    /// What the messages of one attempt have in common.
    number: u32,
    next_at: u64,
}

impl Client {
    pub const fn new() -> Self {
        Self {
            state: State::Idle,
            number: 0,
            next_at: 0,
        }
    }

    pub fn status(&self) -> &'static str {
        match self.state {
            State::Idle => "no_link",
            State::Bound { .. } => "success",
            _ => "in_progress",
        }
    }

    /// When `step` has something to do.
    pub fn deadline(&self) -> Option<u64> {
        // Without a link, the card says when there is one.
        (self.state != State::Idle).then_some(self.next_at)
    }

    /// Does what is due. `is_taken` tells whether somebody has the address of the last
    /// probe.
    pub fn step(
        &mut self,
        now: u64,
        has_link: bool,
        mac: MacAddr,
        random: impl FnOnce() -> u32,
        is_taken: impl FnOnce() -> bool,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        if !has_link {
            // The settings stay, because the cable may come back soon.
            self.state = State::Idle;
            return actions;
        }
        if self.state == State::Idle {
            // Possibly this is another network now.
            self.number = random();
            self.search(now);
        }
        if now < self.next_at {
            return actions;
        }
        match self.state {
            State::Idle => {}
            State::Searching { attempts } => {
                self.state = State::Searching {
                    attempts: attempts.saturating_add(1),
                };
                self.next_at = now + (FIRST_PAUSE << attempts.min(6)).min(MAX_PAUSE);
                let message = Message::new(DISCOVER, self.number, mac);
                actions.push(Action::Send(
                    Ipv4Addr::NONE,
                    Ipv4Addr::BROADCAST,
                    message.finish(),
                ));
            }
            State::Requesting { offer, attempts } => {
                if attempts == REQUEST_ATTEMPTS {
                    self.search(now);
                    return actions;
                }
                self.state = State::Requesting {
                    offer,
                    attempts: attempts + 1,
                };
                self.next_at = now + (FIRST_PAUSE << attempts);
                actions.push(self.request(offer, mac));
            }
            State::Probing { lease } => {
                if is_taken() {
                    let mut message = Message::new(DECLINE, self.number, mac);
                    message.add(OPTION_ADDRESS, &lease.settings.ip.0);
                    message.add(OPTION_SERVER, &lease.server.0);
                    actions.push(Action::Send(
                        Ipv4Addr::NONE,
                        Ipv4Addr::BROADCAST,
                        message.finish(),
                    ));
                    self.number = self.number.wrapping_add(1);
                    self.search(now);
                    self.next_at = now + DECLINE_PAUSE;
                } else {
                    self.bind(lease, now);
                    actions.push(Action::Configure(Some(lease.settings)));
                }
            }
            State::Bound { lease, since } => {
                let Some(length) = lease.length else {
                    self.next_at = u64::MAX;
                    return actions;
                };
                let end = since + length;
                if now >= end {
                    actions.push(Action::Configure(None));
                    self.search(now);
                    return actions;
                }
                // First only the server is asked, and near the end everybody.
                let everybody_at = since + length / 8 * 7;
                let (to, limit) = if now < everybody_at {
                    (lease.server, everybody_at)
                } else {
                    (Ipv4Addr::BROADCAST, end)
                };
                let pause = ((limit - now) / 2).max(MAX_PAUSE);
                self.next_at = (now + pause).min(limit);
                let mut message = Message::new(REQUEST, self.number, mac);
                message.bytes[12..16].copy_from_slice(&lease.settings.ip.0);
                // The answer can go directly to the address.
                message.bytes[10] = 0;
                actions.push(Action::Send(lease.settings.ip, to, message.finish()));
            }
        }
        actions
    }

    fn search(&mut self, now: u64) {
        self.state = State::Searching { attempts: 0 };
        self.next_at = now;
    }

    /// Until when the address counts, if nobody prolongs it.
    pub fn ends_at(&self) -> Option<u64> {
        match self.state {
            State::Bound { lease, since } => lease.length.map(|length| since + length),
            _ => None,
        }
    }

    fn bind(&mut self, lease: Lease, now: u64) {
        self.state = State::Bound { lease, since: now };
        self.next_at = lease.length.map_or(u64::MAX, |length| now + length / 2);
    }

    fn request(&self, offer: Lease, mac: MacAddr) -> Action {
        let mut message = Message::new(REQUEST, self.number, mac);
        message.add(OPTION_ADDRESS, &offer.settings.ip.0);
        message.add(OPTION_SERVER, &offer.server.0);
        Action::Send(Ipv4Addr::NONE, Ipv4Addr::BROADCAST, message.finish())
    }

    /// Handles a message from a server.
    pub fn receive(&mut self, from: Ipv4Addr, bytes: &[u8], mac: MacAddr, now: u64) -> Vec<Action> {
        let mut actions = Vec::new();
        let Some((kind, lease)) = parse(from, bytes, self.number, mac) else {
            return actions;
        };
        match (self.state, kind) {
            (State::Searching { .. }, OFFER) => {
                self.state = State::Requesting {
                    offer: lease,
                    attempts: 1,
                };
                self.next_at = now + FIRST_PAUSE;
                actions.push(self.request(lease, mac));
            }
            (State::Requesting { .. }, ACCEPTED) => {
                self.state = State::Probing { lease };
                self.next_at = now + PROBE_TIME;
                actions.push(Action::Probe(lease.settings.ip));
            }
            (State::Bound { lease: old, .. }, ACCEPTED) => {
                self.bind(lease, now);
                if lease.settings != old.settings {
                    actions.push(Action::Configure(Some(lease.settings)));
                }
            }
            (State::Requesting { .. }, REFUSED) => self.search(now),
            (State::Bound { .. }, REFUSED) => {
                self.search(now);
                actions.push(Action::Configure(None));
            }
            _ => {}
        }
        actions
    }
}

struct Message {
    bytes: Vec<u8>,
}

impl Message {
    fn new(kind: u8, number: u32, mac: MacAddr) -> Self {
        let mut bytes = Vec::from([0; HEADER]);
        // A request over Ethernet.
        bytes[..3].copy_from_slice(&[1, 1, 6]);
        bytes[4..8].copy_from_slice(&number.to_be_bytes());
        // The answer has to go to everybody, because this computer has no address.
        bytes[10] = 0x80;
        bytes[28..34].copy_from_slice(&mac.0);
        bytes[HEADER - 4..].copy_from_slice(&MAGIC);
        let mut message = Self { bytes };
        message.add(OPTION_KIND, &[kind]);
        let [a, b, c, d, e, f] = mac.0;
        message.add(OPTION_CLIENT, &[1, a, b, c, d, e, f]);
        message.add(OPTION_HOST_NAME, b"ristux");
        let wanted = [OPTION_MASK, OPTION_ROUTER, OPTION_NAMES, OPTION_LEASE];
        message.add(OPTION_WANTED, &wanted);
        message
    }

    fn add(&mut self, option: u8, value: &[u8]) {
        self.bytes.push(option);
        self.bytes.push(value.len() as u8);
        self.bytes.extend_from_slice(value);
    }

    fn finish(mut self) -> Vec<u8> {
        self.bytes.push(OPTION_END);
        self.bytes
    }
}

/// The kind of a server's message, and what it offers.
fn parse(from: Ipv4Addr, bytes: &[u8], number: u32, mac: MacAddr) -> Option<(u8, Lease)> {
    let header = bytes.first_chunk::<HEADER>()?;
    let is_answer = header[0] == 2
        && header[4..8] == number.to_be_bytes()
        && header[28..34] == mac.0
        && header[HEADER - 4..] == MAGIC;
    if !is_answer {
        return None;
    }
    let mut kind = None;
    let mut settings = Settings {
        ip: Ipv4Addr([header[16], header[17], header[18], header[19]]),
        mask: Ipv4Addr([255, 255, 255, 0]),
        gateway: None,
        names: [None; 3],
    };
    let mut server = from;
    let mut seconds = DEFAULT_LEASE as u32;
    let mut options = &bytes[HEADER..];
    while let [option, rest @ ..] = options {
        match *option {
            0 => {
                options = rest;
                continue;
            }
            OPTION_END => break,
            _ => {}
        }
        let [len, rest @ ..] = rest else {
            break;
        };
        let Some((value, rest)) = rest.split_at_checked(usize::from(*len)) else {
            break;
        };
        options = rest;
        let word = value.first_chunk::<4>().copied();
        match (*option, word) {
            (OPTION_KIND, _) => kind = value.first().copied(),
            (OPTION_MASK, Some(word)) => settings.mask = Ipv4Addr(word),
            (OPTION_ROUTER, Some(word)) => settings.gateway = Some(Ipv4Addr(word)),
            (OPTION_NAMES, Some(_)) => {
                let (words, _) = value.as_chunks::<4>();
                for (name, word) in settings.names.iter_mut().zip(words) {
                    *name = Some(Ipv4Addr(*word));
                }
            }
            (OPTION_SERVER, Some(word)) => server = Ipv4Addr(word),
            (OPTION_LEASE, Some(word)) => seconds = u32::from_be_bytes(word),
            _ => {}
        }
    }
    let kind = kind?;
    let ip = settings.ip;
    let is_usable = !ip.is_unspecified() && !ip.is_loopback() && !ip.is_broadcast();
    if kind != REFUSED && !is_usable {
        return None;
    }
    // Shorter ones would only cause traffic.
    let length = (seconds != u32::MAX).then(|| u64::from(seconds).max(60) * 1000);
    Some((
        kind,
        Lease {
            settings,
            server,
            length,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays a server with a clock of its own, through a whole life of an address.
    fn self_test() -> bool {
        const MAC: MacAddr = MacAddr([2, 0, 0, 0, 0, 1]);
        const SERVER: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
        const LEASE: u32 = 600;
        let expected = Settings {
            ip: Ipv4Addr([10, 0, 2, 15]),
            mask: Ipv4Addr([255, 255, 255, 0]),
            gateway: Some(SERVER),
            names: [Some(Ipv4Addr([10, 0, 2, 3])), None, None],
        };
        let answer = |kind: u8| {
            let mut message = Message::new(kind, 7, MAC);
            message.bytes[0] = 2;
            message.bytes[16..20].copy_from_slice(&expected.ip.0);
            message.add(OPTION_MASK, &expected.mask.0);
            message.add(OPTION_ROUTER, &SERVER.0);
            message.add(OPTION_NAMES, &[10, 0, 2, 3]);
            message.add(OPTION_LEASE, &LEASE.to_be_bytes());
            message.add(OPTION_SERVER, &SERVER.0);
            message.finish()
        };
        let end = u64::from(LEASE) * 1000;
        let mut client = Client::new();
        let step = |client: &mut Client, now, is_taken| client.step(now, true, MAC, || 7, || is_taken);
        let sends =
            |actions: &[Action], to| matches!(actions, [Action::Send(_, target, _)] if *target == to);

        // Without a cable nothing happens, and without a server it asks again and again.
        let is_quiet = client.step(0, false, MAC, || 7, || false).is_empty();
        let asks = [0, 1000, 3000].map(|now| sends(&step(&mut client, now, false), EVERYBODY));
        let waits = step(&mut client, 3500, false).is_empty();
        // Somebody else has the address the first time.
        let mut now = 4000;
        let mut results = Vec::from([is_quiet, asks == [true; 3], waits]);
        for is_taken in [true, false] {
            let request = client.receive(SERVER, &answer(OFFER), MAC, now);
            let probe = client.receive(SERVER, &answer(ACCEPTED), MAC, now);
            results.push(sends(&request, EVERYBODY) && probe == [Action::Probe(expected.ip)]);
            now += PROBE_TIME;
            let decision = step(&mut client, now, is_taken);
            if is_taken {
                results.push(sends(&decision, EVERYBODY));
                client.number = 7;
                now += DECLINE_PAUSE;
                results.push(sends(&step(&mut client, now, false), EVERYBODY));
            } else {
                results.push(decision == [Action::Configure(Some(expected))]);
            }
        }
        // After half the time it asks its server, near the end everybody, and then it stops.
        results.push(step(&mut client, now + end / 2 - 1, false).is_empty());
        results.push(sends(&step(&mut client, now + end / 2, false), SERVER));
        results.push(
            client
                .receive(SERVER, &answer(ACCEPTED), MAC, now + end / 2)
                .is_empty(),
        );
        now += end / 2;
        results.push(sends(
            &step(&mut client, now + end / 8 * 7, false),
            EVERYBODY,
        ));
        results.push(step(&mut client, now + end, false) == [Action::Configure(None)]);
        // Messages that are cut off or for somebody else do nothing.
        let whole = answer(OFFER);
        results.push((0..whole.len() - 1).all(|len| {
            let known = parse(SERVER, &whole[..len], 7, MAC);
            known.is_none_or(|(kind, _)| kind == OFFER)
        }));
        results.push(parse(SERVER, &whole, 8, MAC).is_none());
        results.into_iter().all(|is_right| is_right)
    }

    const EVERYBODY: Ipv4Addr = Ipv4Addr::BROADCAST;

    #[test]
    fn all_is_right() {
        assert!(self_test());
    }
}
