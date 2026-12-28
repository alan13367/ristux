//! Decides which network to join, and does it. This has no files and no clock of its own, so that
//! tests can play the radio, the access point, and the time.

use std::{collections::VecDeque, time::Duration};

use ristux_wireless::{
    Security,
    control::{Event, Request},
    frame::{self, Address, Answer, Network},
    intel::join::Key,
    password_element,
};

use crate::{
    login::{Login, LoginError, Secret},
    saved::{Known, Saved},
};

/// How long the access point may take for each step, and how often to ask again.
const STEP: Duration = Duration::from_millis(400);
const TRIES: u32 = 5;
const LOGIN: Duration = Duration::from_secs(5);
/// Nobody searches all the time, because the radio cannot do anything else then.
const PAUSE: Duration = Duration::from_secs(15);
const LONG_PAUSE: Duration = Duration::from_secs(120);
/// A search that never ends.
const LONGEST_SEARCH: Duration = Duration::from_secs(30);
/// So many beacons without one that arrives mean that the network is gone. It is about 5 s.
const SILENCE: u32 = 50;
/// How long what was found counts.
const FRESH: Duration = Duration::from_secs(60);

/// Why joining did not work, or why it ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Problem {
    NotFound,
    WrongPassword,
    NeedsPassword,
    /// It wants something that Ristux cannot do yet, such as WPA3 without WPA2.
    NotSupported,
    /// The access point does not want us, with its reason.
    Refused(u16),
    NoAnswer,
    /// It protects itself in another way than it said.
    Suspicious,
    Lost,
}

impl Problem {
    const NAMED: [(Self, &str); 7] = [
        (Self::NotFound, "not-found"),
        (Self::WrongPassword, "wrong-password"),
        (Self::NeedsPassword, "needs-password"),
        (Self::NotSupported, "not-supported"),
        (Self::NoAnswer, "no-answer"),
        (Self::Suspicious, "suspicious"),
        (Self::Lost, "lost"),
    ];

    /// For programs, which say it in their own words.
    pub fn to_word(self) -> String {
        if let Self::Refused(reason) = self {
            return format!("refused {reason}");
        }
        let mut named = Self::NAMED.iter();
        let word = named.find(|(problem, _)| *problem == self);
        word.map_or("", |(_, word)| word).to_owned()
    }

    pub fn from_word(word: &str) -> Option<Self> {
        if let Some(reason) = word.strip_prefix("refused ") {
            return reason.parse().ok().map(Self::Refused);
        }
        let mut named = Self::NAMED.iter();
        named.find(|(_, name)| *name == word).map(|(problem, _)| *problem)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum State {
    Off,
    /// The radio does not work, and why.
    Broken(String),
    Free,
    Joining(Vec<u8>),
    Joined(Vec<u8>),
}

/// A network with its strongest access point, and since when that is known.
#[derive(Clone, Debug)]
pub struct Found {
    pub network: Network,
    seen: Duration,
}

enum Phase {
    /// The kernel prepares the chip.
    Preparing,
    Asking { tries: u32 },
    Entering { tries: u32 },
    LoggingIn,
    Joined,
}

/// The network that is joined, or will be.
struct Attempt {
    network: Network,
    known: Known,
    phase: Phase,
    deadline: Option<Duration>,
    login: Option<Login>,
    /// Somebody has asked for it, and waits for the result.
    is_wanted: bool,
}

/// What the kernel's next answer is about.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Asked {
    Start,
    Search,
    Connect,
    Other,
}

pub struct Station {
    pub saved: Saved,
    state: State,
    own: Option<Address>,
    country: [u8; 2],
    found: Vec<Found>,
    attempt: Option<Attempt>,
    is_searching: bool,
    search_ends: Duration,
    /// When to look for known networks again.
    next_search: Duration,
    searches: u32,
    /// Somebody wants to join this one as soon as it is found.
    wanted: Option<Known>,
    /// Access points that did not work, and until when they are left out.
    avoided: Vec<(Address, Duration)>,
    requests: Vec<Request>,
    asked: VecDeque<Asked>,
    results: Vec<Result<(), Problem>>,
    /// Makes random numbers.
    random: fn() -> [u8; 32],
    /// Grows whenever something changes that programs can see.
    pub version: u64,
}

impl Station {
    pub fn new(saved: Saved, random: fn() -> [u8; 32]) -> Self {
        let mut station = Self {
            saved,
            state: State::Off,
            own: None,
            country: *b"00",
            found: Vec::new(),
            attempt: None,
            is_searching: false,
            search_ends: Duration::ZERO,
            next_search: Duration::ZERO,
            searches: 0,
            wanted: None,
            avoided: Vec::new(),
            requests: Vec::new(),
            asked: VecDeque::new(),
            results: Vec::new(),
            random,
            version: 0,
        };
        if station.saved.is_on {
            station.ask(Request::Start, Asked::Start);
        }
        station
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn country(&self) -> [u8; 2] {
        self.country
    }

    pub fn is_searching(&self) -> bool {
        self.is_searching
    }

    /// The access point that is joined.
    pub fn joined(&self) -> Option<&Network> {
        let attempt = self.attempt.as_ref()?;
        matches!(attempt.phase, Phase::Joined).then_some(&attempt.network)
    }

    /// One entry for each name, the strongest first. Those that hide their name are left out.
    pub fn networks(&self) -> Vec<&Network> {
        let mut list: Vec<&Network> = Vec::new();
        for Found { network, .. } in &self.found {
            if network.name.is_empty() {
                continue;
            }
            match list.iter_mut().find(|other| other.name == network.name) {
                Some(other) if other.signal < network.signal => *other = network,
                Some(_) => {}
                None => list.push(network),
            }
        }
        list.sort_by_key(|network| std::cmp::Reverse(network.signal));
        list
    }

    /// What the kernel should do, in this order.
    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// How attempts ended that somebody has asked for.
    pub fn take_results(&mut self) -> Vec<Result<(), Problem>> {
        std::mem::take(&mut self.results)
    }

    pub fn turn_on(&mut self, is_on: bool) {
        self.saved.is_on = is_on;
        if is_on && matches!(self.state, State::Off | State::Broken(_)) {
            self.ask(Request::Start, Asked::Start);
        } else if !is_on {
            self.leave();
            self.cancel_wanted(Problem::Lost);
            self.ask(Request::Stop, Asked::Other);
            self.is_searching = false;
            self.own = None;
            self.found.clear();
            self.change(State::Off);
        }
    }

    /// Whether the radio is there, or will be in a moment.
    pub fn has_radio(&self) -> bool {
        self.own.is_some() || self.is_starting()
    }

    fn is_starting(&self) -> bool {
        self.saved.is_on && self.asked.contains(&Asked::Start)
    }

    pub fn search(&mut self, now: Duration) {
        if self.is_searching {
            return;
        }
        if self.own.is_none() {
            // It begins when the radio has started.
            self.is_searching = self.is_starting();
            self.search_ends = now + LONGEST_SEARCH;
            return;
        }
        // Hidden networks only answer to their name. One in each search is enough.
        let wanted = self.wanted.iter().chain(&self.saved.networks);
        let hidden: Vec<&Known> = wanted.filter(|known| known.is_hidden).collect();
        let name = match hidden.len() {
            0 => None,
            count => Some(hidden[self.searches as usize % count].name.clone()),
        };
        self.searches += 1;
        self.is_searching = true;
        self.search_ends = now + LONGEST_SEARCH;
        self.version += 1;
        self.ask(Request::Search { name }, Asked::Search);
    }

    /// Joins a network. The result comes with `take_results`.
    pub fn join(&mut self, known: Known, now: Duration) {
        self.cancel_wanted(Problem::Lost);
        self.leave();
        // Nobody waits for the attempt before any more.
        self.results.clear();
        self.avoided.clear();
        self.wanted = Some(known);
        let is_fresh = |found: &Found| now.saturating_sub(found.seen) < FRESH;
        self.found.retain(is_fresh);
        if !self.try_wanted(now) {
            self.search(now);
        }
    }

    /// Leaves the network, and does not join another one until somebody asks.
    pub fn disconnect(&mut self) {
        self.cancel_wanted(Problem::Lost);
        self.leave();
        self.next_search = Duration::MAX;
        if self.own.is_some() {
            self.change(State::Free);
        }
    }

    pub fn forget(&mut self, name: &[u8]) -> bool {
        if self.attempt.as_ref().is_some_and(|it| it.known.name == name) {
            self.disconnect();
        }
        self.version += 1;
        self.saved.forget(name)
    }

    /// When `tick` has something to do.
    pub fn deadline(&self) -> Option<Duration> {
        let search = self.is_searching.then_some(self.search_ends);
        let attempt = self.attempt.as_ref().and_then(|attempt| attempt.deadline);
        let looks = self.own.is_some()
            && !self.is_searching
            && self.attempt.is_none()
            && !self.saved.networks.is_empty()
            && self.next_search != Duration::MAX;
        let next = looks.then_some(self.next_search);
        [search, attempt, next].into_iter().flatten().min()
    }

    pub fn tick(&mut self, now: Duration) {
        if self.is_searching && now >= self.search_ends {
            self.end_search(now);
        }
        if let Some(attempt) = &mut self.attempt
            && attempt.deadline.is_some_and(|deadline| now >= deadline)
        {
            let next = match attempt.phase {
                Phase::Asking { tries } if tries < TRIES => {
                    attempt.phase = Phase::Asking { tries: tries + 1 };
                    self.own.map(|own| frame::ask_to_join(own, attempt.network.address))
                }
                Phase::Entering { tries } if tries < TRIES => {
                    attempt.phase = Phase::Entering { tries: tries + 1 };
                    self.own.map(|own| frame::join(own, &attempt.network))
                }
                _ => None,
            };
            match next {
                Some(frame) => {
                    attempt.deadline = Some(now + STEP);
                    self.ask(Request::Send { frame }, Asked::Other);
                }
                None => {
                    // An access point says nothing when the password is wrong.
                    let has_begun = attempt.login.as_ref().is_some_and(Login::has_begun);
                    let problem = match has_begun {
                        true => Problem::WrongPassword,
                        false => Problem::NoAnswer,
                    };
                    self.fail(problem, now);
                }
            }
        }
        if self.deadline().is_some_and(|deadline| now >= deadline) && self.attempt.is_none() {
            self.search(now);
        }
    }

    pub fn receive(&mut self, event: Event, now: Duration) {
        match event {
            Event::Done => {
                if self.asked.pop_front() == Some(Asked::Connect) {
                    self.begin(now);
                }
            }
            Event::Failed(reason) => match self.asked.pop_front() {
                Some(Asked::Start) => {
                    self.is_searching = false;
                    self.cancel_wanted(Problem::Lost);
                    self.change(State::Broken(reason));
                }
                Some(Asked::Search) => self.end_search(now),
                Some(Asked::Connect) => self.fail(Problem::NoAnswer, now),
                _ => {}
            },
            Event::Started {
                address, country, ..
            } => {
                if self.saved.is_on {
                    self.own = Some(address);
                    self.country = country;
                    self.next_search = now;
                    self.change(State::Free);
                    if std::mem::take(&mut self.is_searching) {
                        self.search(now);
                    }
                }
            }
            Event::Stopped(reason) => {
                self.attempt = None;
                self.own = None;
                self.is_searching = false;
                self.found.clear();
                self.cancel_wanted(Problem::Lost);
                self.change(State::Broken(reason));
            }
            Event::SearchEnd => self.end_search(now),
            Event::Silence { beacons } => {
                if beacons >= SILENCE && self.joined().is_some() {
                    self.fail(Problem::Lost, now);
                }
            }
            Event::Frame {
                channel,
                signal,
                bytes,
            } => {
                if let Some(network) = Network::parse(&bytes, channel, signal) {
                    self.add_found(network, now);
                } else if let Some(own) = self.own
                    && let Some(answer) = Answer::parse(&bytes, own)
                    && bytes.get(10..16) == self.attempt.as_ref().map(|it| &it.network.address[..])
                {
                    self.answered(answer, own, now);
                }
            }
            Event::Login { contents } => self.log_in(&contents, now),
        }
    }

    fn ask(&mut self, request: Request, about: Asked) {
        self.requests.push(request);
        self.asked.push_back(about);
    }

    fn change(&mut self, state: State) {
        if self.state != state {
            self.state = state;
            self.version += 1;
        }
    }

    fn cancel_wanted(&mut self, problem: Problem) {
        if self.wanted.take().is_some() {
            self.results.push(Err(problem));
        }
    }

    fn add_found(&mut self, network: Network, now: Duration) {
        self.found.retain(|it| it.network.address != network.address);
        self.found.push(Found { network, seen: now });
    }

    fn end_search(&mut self, now: Duration) {
        if !std::mem::take(&mut self.is_searching) {
            return;
        }
        self.version += 1;
        self.found.retain(|found| now.saturating_sub(found.seen) < FRESH);
        self.avoided.retain(|(_, until)| *until > now);
        if self.attempt.is_some() {
            return;
        }
        if self.wanted.is_some() {
            if !self.try_wanted(now) {
                self.cancel_wanted(Problem::NotFound);
                self.next_search = now;
            }
            return;
        }
        if self.next_search == Duration::MAX || self.try_known(now) {
            return;
        }
        // Looks often at first, and then seldom.
        let pause = if self.searches < 10 { PAUSE } else { LONG_PAUSE };
        self.next_search = now + pause;
    }

    /// The best access point for a network that is fit for what we know about it.
    fn best(&self, known: &Known) -> Option<(&Network, i32)> {
        /// 5 GHz is faster and less crowded, as long as it is strong enough.
        const LEAST: i8 = -72;
        const BONUS: i32 = 15;
        let score = |network: &Network| {
            let is_good = network.channel.band == ristux_wireless::Band::High;
            let bonus = if is_good && network.signal > LEAST { BONUS } else { 0 };
            i32::from(network.signal) + bonus
        };
        let networks = self.found.iter().map(|found| &found.network);
        networks
            .filter(|network| network.name == known.name && check(known, network).is_ok())
            .filter(|network| self.avoided.iter().all(|(address, _)| *address != network.address))
            .map(|network| (network, score(network)))
            .max_by_key(|(_, score)| *score)
    }

    /// Whether the network that somebody wants was there, or cannot be joined at all.
    fn try_wanted(&mut self, now: Duration) -> bool {
        let Some(known) = self.wanted.clone() else {
            return false;
        };
        if let Some((network, _)) = self.best(&known) {
            let network = network.clone();
            self.wanted = None;
            self.start(network, known, true, now);
            return true;
        }
        let mut networks = self.found.iter().map(|found| &found.network);
        let problem = networks
            .find(|network| network.name == known.name)
            .and_then(|network| check(&known, network).err());
        if let Some(problem) = problem {
            self.cancel_wanted(problem);
        }
        problem.is_some()
    }

    fn try_known(&mut self, now: Duration) -> bool {
        let known = self.saved.networks.iter();
        let choices = known.filter_map(|known| {
            let (network, score) = self.best(known)?;
            Some((network.clone(), known.clone(), score))
        });
        match choices.max_by_key(|(_, _, score)| *score) {
            Some((network, known, _)) => {
                self.start(network, known, false, now);
                true
            }
            None => false,
        }
    }

    fn start(&mut self, network: Network, known: Known, is_wanted: bool, now: Duration) {
        const PATIENCE: Duration = Duration::from_secs(10);
        self.change(State::Joining(network.name.clone()));
        let request = Request::Connect {
            address: network.address,
            channel: network.channel,
            interval: network.interval,
            period: network.group_period().unwrap_or(1),
        };
        self.attempt = Some(Attempt {
            network,
            known,
            phase: Phase::Preparing,
            deadline: Some(now + PATIENCE),
            login: None,
            is_wanted,
        });
        // The kernel ends a search for this.
        self.is_searching = false;
        self.ask(request, Asked::Connect);
    }

    /// The chip is on the channel of the network.
    fn begin(&mut self, now: Duration) {
        // An older attempt may have been given up, and its answer comes late.
        let is_last = !self.asked.contains(&Asked::Connect);
        let (Some(attempt), Some(own)) = (&mut self.attempt, self.own) else {
            return;
        };
        if is_last && matches!(attempt.phase, Phase::Preparing) {
            attempt.phase = Phase::Asking { tries: 1 };
            attempt.deadline = Some(now + STEP);
            let frame = frame::ask_to_join(own, attempt.network.address);
            self.ask(Request::Send { frame }, Asked::Other);
        }
    }

    fn answered(&mut self, answer: Answer, own: Address, now: Duration) {
        let Some(attempt) = &mut self.attempt else {
            return;
        };
        match (answer, &attempt.phase) {
            (Answer::Known { status: 0 }, Phase::Asking { .. }) => {
                attempt.phase = Phase::Entering { tries: 1 };
                attempt.deadline = Some(now + STEP);
                let frame = frame::join(own, &attempt.network);
                self.ask(Request::Send { frame }, Asked::Other);
            }
            (Answer::Joined { status: 0, number }, Phase::Entering { .. }) => {
                let secret = attempt.known.secret.clone();
                let is_protected = secret.is_some();
                attempt.login = secret.map(|secret| {
                    let theirs = attempt.network.protection().unwrap_or_default().to_vec();
                    let ours = password_element();
                    let address = attempt.network.address;
                    Login::new(secret, own, address, theirs, ours, (self.random)())
                });
                attempt.phase = Phase::LoggingIn;
                attempt.deadline = Some(now + LOGIN);
                let request = Request::Joined {
                    number,
                    is_protected,
                };
                self.ask(request, Asked::Other);
                if !is_protected {
                    self.finish();
                }
            }
            (Answer::Known { status }, Phase::Asking { .. })
            | (Answer::Joined { status, .. }, Phase::Entering { .. }) => {
                self.fail(Problem::Refused(status), now);
            }
            (Answer::End { reason }, phase) => {
                /// What access points say when the second message of the login was wrong, or when
                /// it did not come.
                const WRONG_LOGIN: [u16; 4] = [2, 14, 15, 23];
                let problem = match phase {
                    Phase::Preparing => return,
                    Phase::Joined => Problem::Lost,
                    Phase::LoggingIn if WRONG_LOGIN.contains(&reason) => Problem::WrongPassword,
                    _ => Problem::Refused(reason),
                };
                self.fail(problem, now);
            }
            _ => {}
        }
    }

    fn log_in(&mut self, contents: &[u8], now: Duration) {
        let Some(login) = self.attempt.as_mut().and_then(|it| it.login.as_mut()) else {
            return;
        };
        let reply = match login.receive(contents) {
            Ok(reply) => reply,
            Err(LoginError::Different) => return self.fail(Problem::Suspicious, now),
            Err(LoginError::NoGroupKey) => return self.fail(Problem::NotSupported, now),
        };
        if let Some(contents) = reply.message {
            self.ask(Request::SendLogin { contents }, Asked::Other);
        }
        for key in reply.keys {
            self.use_key(key);
        }
        if reply.is_done {
            self.finish();
        }
    }

    fn use_key(&mut self, key: Key) {
        self.ask(Request::UseKey(key), Asked::Other);
    }

    /// Other programs can use the network now.
    fn finish(&mut self) {
        let Some(attempt) = &mut self.attempt else {
            return;
        };
        if matches!(attempt.phase, Phase::Joined) {
            return;
        }
        attempt.phase = Phase::Joined;
        attempt.deadline = None;
        let name = attempt.network.name.clone();
        if std::mem::take(&mut attempt.is_wanted) {
            // Only what works is worth being remembered.
            self.saved.remember(attempt.known.clone());
            self.results.push(Ok(()));
        }
        self.searches = 0;
        self.avoided.clear();
        self.ask(Request::Open, Asked::Other);
        self.change(State::Joined(name));
    }

    /// Gives up, and looks for another access point after a while.
    fn fail(&mut self, problem: Problem, now: Duration) {
        const AVOIDED: Duration = Duration::from_secs(60);
        let Some(attempt) = self.attempt.take() else {
            return;
        };
        self.ask(Request::Leave, Asked::Other);
        if problem != Problem::Lost {
            self.avoided.push((attempt.network.address, now + AVOIDED));
        }
        self.change(State::Free);
        self.next_search = now;
        if !attempt.is_wanted {
            return;
        }
        // The same network can have other access points, but the password is the same there.
        self.wanted = Some(attempt.known);
        let is_final = matches!(problem, Problem::WrongPassword | Problem::Suspicious);
        if is_final || !self.try_wanted(now) {
            self.cancel_wanted(problem);
        }
    }

    /// Says goodbye, if there is somebody.
    fn leave(&mut self) {
        let Some(attempt) = self.attempt.take() else {
            return;
        };
        if let (Some(own), Phase::Joined | Phase::LoggingIn) = (self.own, &attempt.phase) {
            let frame = frame::leave(own, attempt.network.address);
            self.ask(Request::Send { frame }, Asked::Other);
        }
        if attempt.is_wanted {
            self.results.push(Err(Problem::Lost));
        }
        self.ask(Request::Leave, Asked::Other);
        self.version += 1;
    }
}

/// Whether what we know is enough for a network.
fn check(known: &Known, network: &Network) -> Result<(), Problem> {
    match (&known.secret, &network.security) {
        (None, Security::Open) => Ok(()),
        // Somebody could copy the name of a protected network, and hear everything.
        (Some(_), Security::Open) => Err(Problem::Suspicious),
        (Some(_), security) if security.takes_password() => Ok(()),
        (None, security) if security.takes_password() => Err(Problem::NeedsPassword),
        _ => Err(Problem::NotSupported),
    }
}

/// What a password and a name make, or None if the password cannot be one.
pub fn known(name: &[u8], password: Option<&str>, is_hidden: bool) -> Option<Known> {
    let secret = match password {
        Some(password) => Some(Secret::new(password, name)?),
        None => None,
    };
    Some(Known {
        name: name.to_vec(),
        secret,
        is_hidden,
    })
}

#[cfg(test)]
mod tests {
    use ristux_wireless::Channel;

    use super::*;
    use crate::login::access_point::AccessPoint;

    const OWN: Address = [2, 1, 1, 1, 1, 1];
    const POINT: Address = [2, 9, 9, 9, 9, 9];
    const SECOND: Duration = Duration::from_secs(1);

    fn beacon(address: Address, name: &[u8], channel: u8, is_open: bool) -> Event {
        let capabilities: u16 = if is_open { 1 } else { 0x11 };
        let mut bytes = vec![0x80, 0, 0, 0];
        bytes.extend([0xff; 6]);
        bytes.extend(address);
        bytes.extend(address);
        bytes.extend([0; 2 + 8]);
        bytes.extend(100u16.to_le_bytes());
        bytes.extend(capabilities.to_le_bytes());
        bytes.extend(frame::element(0, name));
        if !is_open {
            bytes.extend(frame::password_element());
        }
        Event::Frame {
            channel: Channel::new(channel),
            signal: -50,
            bytes,
        }
    }

    fn answer(kind: u8, contents: &[u8]) -> Event {
        let mut bytes = vec![kind, 0, 0, 0];
        bytes.extend(OWN);
        bytes.extend(POINT);
        bytes.extend(POINT);
        bytes.extend([0; 2]);
        bytes.extend(contents);
        Event::Frame {
            channel: Channel::new(6),
            signal: -50,
            bytes,
        }
    }

    /// Plays the kernel: says that everything was done, and returns the requests.
    fn work(station: &mut Station, now: Duration) -> Vec<Request> {
        let mut all = Vec::new();
        loop {
            let requests = station.take_requests();
            if requests.is_empty() {
                return all;
            }
            for request in requests {
                if request == Request::Start {
                    let started = Event::Started {
                        address: OWN,
                        country: *b"ES",
                        channels: vec![],
                    };
                    station.receive(started, now);
                }
                station.receive(Event::Done, now);
                all.push(request);
            }
        }
    }

    fn station(networks: Vec<Known>) -> Station {
        let saved = Saved {
            is_on: true,
            networks,
        };
        let mut station = Station::new(saved, || [0x33; 32]);
        assert_eq!(work(&mut station, Duration::ZERO), [Request::Start]);
        assert_eq!(*station.state(), State::Free);
        station
    }

    #[test]
    fn a_wish_waits_until_the_radio_has_started() {
        let mut station = station(vec![]);
        station.turn_on(false);
        work(&mut station, SECOND);
        assert!(!station.has_radio());
        station.search(SECOND);
        assert!(!station.is_searching());

        station.turn_on(true);
        assert!(station.has_radio());
        station.join(home(), SECOND);
        assert!(station.is_searching());
        assert_eq!(work(&mut station, SECOND), [Request::Start, Request::Search { name: None }]);
        assert_eq!(station.take_results(), []);

        // It may also fail to start.
        station.turn_on(false);
        work(&mut station, SECOND);
        station.take_results();
        station.turn_on(true);
        station.join(home(), SECOND);
        station.take_requests();
        station.receive(Event::Failed("broken".into()), SECOND);
        assert!(!station.is_searching() && !station.has_radio());
        assert_eq!(station.take_results(), [Err(Problem::Lost)]);
    }

    fn home() -> Known {
        known(b"home", Some("a good password"), false).unwrap()
    }

    /// Goes on until the login begins.
    fn enter(station: &mut Station, now: Duration) {
        let requests = work(station, now);
        assert!(matches!(&requests[..], [Request::Connect { .. }, Request::Send { .. }]));
        station.receive(answer(0xb0, &[0, 0, 2, 0, 0, 0]), now);
        assert!(matches!(&work(station, now)[..], [Request::Send { frame }] if frame[0] == 0));
        station.receive(answer(0x10, &[1, 0, 0, 0, 7, 0xc0]), now);
    }

    fn sent_login(requests: &[Request]) -> &[u8] {
        let login = requests.iter().find_map(|request| match request {
            Request::SendLogin { contents } => Some(contents),
            _ => None,
        });
        login.expect("a part of the login")
    }

    fn log_in(station: &mut Station, password: &str, now: Duration) -> bool {
        let secret = Secret::new(password, b"home").unwrap();
        let mut point = AccessPoint::new(secret, POINT, OWN, password_element());
        let contents = point.first();
        station.receive(Event::Login { contents }, now);
        if !point.second(sent_login(&work(station, now))) {
            return false;
        }
        let contents = point.third();
        station.receive(Event::Login { contents }, now);
        let requests = work(station, now);
        assert!(point.is_answer(sent_login(&requests)));
        // The answer goes out before the keys are used, and then the network opens.
        assert!(matches!(
            &requests[..],
            [
                Request::SendLogin { .. },
                Request::UseKey(Key { is_group: false, .. }),
                Request::UseKey(Key { is_group: true, .. }),
                Request::Open
            ]
        ));
        true
    }

    #[test]
    fn known_networks_are_joined_by_themselves() {
        let mut station = station(vec![home()]);
        station.tick(SECOND);
        assert_eq!(work(&mut station, SECOND), [Request::Search { name: None }]);
        station.receive(beacon([8; 6], b"other", 1, true), SECOND);
        station.receive(beacon(POINT, b"home", 6, false), SECOND);
        station.receive(Event::SearchEnd, SECOND);
        assert_eq!(*station.state(), State::Joining(b"home".to_vec()));
        enter(&mut station, SECOND);
        let joined = Request::Joined {
            number: 7,
            is_protected: true,
        };
        assert_eq!(work(&mut station, SECOND), [joined]);
        assert!(log_in(&mut station, "a good password", SECOND));
        assert_eq!(*station.state(), State::Joined(b"home".to_vec()));
        assert_eq!((station.deadline(), station.take_results().len()), (None, 0));

        // The access point sends everybody away, so it looks again.
        station.receive(answer(0xc0, &[3, 0]), 2 * SECOND);
        assert_eq!(*station.state(), State::Free);
        station.tick(2 * SECOND);
        let requests = work(&mut station, 2 * SECOND);
        assert_eq!(requests, [Request::Leave, Request::Search { name: None }]);
    }

    #[test]
    fn a_new_network_is_remembered_if_it_works() {
        let mut station = station(vec![]);
        assert_eq!(station.deadline(), None);
        station.join(home(), SECOND);
        assert_eq!(work(&mut station, SECOND), [Request::Search { name: None }]);
        station.receive(beacon(POINT, b"home", 6, false), SECOND);
        station.receive(Event::SearchEnd, SECOND);
        enter(&mut station, SECOND);
        work(&mut station, SECOND);
        assert!(station.saved.networks.is_empty());
        assert!(log_in(&mut station, "a good password", SECOND));
        assert_eq!(station.take_results(), [Ok(())]);
        assert_eq!(station.saved.networks, [home()]);

        assert!(station.forget(b"home"));
        assert_eq!(*station.state(), State::Free);
        let requests = work(&mut station, SECOND);
        let [Request::Send { frame }, Request::Leave] = &requests[..] else {
            panic!("{requests:?}");
        };
        assert_eq!(frame[0], 0xc0);
        assert_eq!(station.deadline(), None);
    }

    #[test]
    fn a_wrong_password_is_noticed() {
        let mut station = station(vec![]);
        station.receive(beacon(POINT, b"home", 6, false), SECOND);
        station.join(home(), SECOND);
        enter(&mut station, SECOND);
        work(&mut station, SECOND);
        assert!(!log_in(&mut station, "another password", SECOND));
        let deadline = station.deadline().unwrap();
        station.tick(deadline);
        assert_eq!(station.take_results(), [Err(Problem::WrongPassword)]);
        assert!(station.saved.networks.is_empty());
        assert_eq!(*station.state(), State::Free);
    }

    #[test]
    fn a_silent_access_point_is_asked_again() {
        let mut station = station(vec![]);
        station.receive(beacon(POINT, b"home", 6, false), SECOND);
        station.join(home(), SECOND);
        work(&mut station, SECOND);
        let mut asked = 1;
        while let Some(deadline) = station.deadline() {
            station.tick(deadline);
            let requests = work(&mut station, deadline);
            asked += requests.iter().filter(|it| matches!(it, Request::Send { .. })).count();
        }
        assert_eq!(asked as u32, TRIES);
        assert_eq!(station.take_results(), [Err(Problem::NoAnswer)]);
    }

    #[test]
    fn unsafe_copies_are_not_joined() {
        let mut station = station(vec![home()]);
        station.receive(beacon(POINT, b"home", 6, true), SECOND);
        station.tick(SECOND);
        work(&mut station, SECOND);
        station.receive(Event::SearchEnd, SECOND);
        assert_eq!(*station.state(), State::Free);
        station.join(home(), SECOND);
        assert_eq!(station.take_results(), [Err(Problem::Suspicious)]);
        station.receive(beacon([8; 6], b"cafe", 6, false), SECOND);
        station.join(known(b"cafe", None, false).unwrap(), SECOND);
        assert_eq!(station.take_results(), [Err(Problem::NeedsPassword)]);
        station.join(known(b"nowhere", None, false).unwrap(), SECOND);
        work(&mut station, SECOND);
        station.receive(Event::SearchEnd, SECOND);
        assert_eq!(station.take_results(), [Err(Problem::NotFound)]);
    }

    #[test]
    fn open_and_hidden_networks_work() {
        let mut station = station(vec![]);
        station.join(known(b"cafe", None, true).unwrap(), SECOND);
        let search = Request::Search {
            name: Some(b"cafe".to_vec()),
        };
        assert_eq!(work(&mut station, SECOND), [search]);
        station.receive(beacon(POINT, b"cafe", 6, true), SECOND);
        station.receive(Event::SearchEnd, SECOND);
        enter(&mut station, SECOND);
        let joined = Request::Joined {
            number: 7,
            is_protected: false,
        };
        assert_eq!(work(&mut station, SECOND), [joined, Request::Open]);
        // Few beacons that are missing do not matter.
        station.receive(Event::Silence { beacons: 10 }, SECOND);
        assert!(station.joined().is_some());
        station.receive(Event::Silence { beacons: 60 }, SECOND);
        assert!(station.joined().is_none());
    }

    #[test]
    fn turning_it_off_ends_everything() {
        let mut station = station(vec![home()]);
        station.turn_on(false);
        assert_eq!((station.state(), station.deadline()), (&State::Off, None));
        assert_eq!(work(&mut station, SECOND), [Request::Stop]);
        station.turn_on(true);
        assert_eq!(work(&mut station, SECOND), [Request::Start]);
        station.receive(Event::Stopped("too hot".into()), SECOND);
        assert_eq!(*station.state(), State::Broken("too hot".into()));
    }
}
