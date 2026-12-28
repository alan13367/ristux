//! What strangers may send: bytes without sense, messages that are almost right, and segments in the
//! middle of connections of others. Nothing of it may stop the kernel, and data has to arrive as it was.
//!
//! The numbers are always the same ones, so that a failure can be repeated. `ROUNDS=20` does so many
//! times as much, with other numbers.

use ristux_net::{
    MacAddr, SocketError,
    address::{IpAddr, Ipv4Addr, Ipv6Addr},
    connection::{Connection, State},
    dhcp::{self, Client},
    discovery::Message,
    firewall::{Firewall, Plan},
    packet::{Content, MAX_PACKET, Packet, Parsed, Quoted, SMALLEST_MTU},
    parcels::Parcels,
    segment::{Segment, Seq},
};

/// Counts up from a number in a way that looks random.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }

    fn below(&mut self, end: usize) -> usize {
        self.next() as usize % end
    }

    fn one_in(&mut self, count: usize) -> bool {
        self.below(count) == 0
    }

    fn bytes(&mut self, most: usize) -> Vec<u8> {
        let len = self.below(most + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// Changes, cuts, or extends a message a little.
    fn damage(&mut self, bytes: &mut Vec<u8>) {
        for _ in 0..self.below(4) {
            if bytes.is_empty() {
                return;
            }
            let at = self.below(bytes.len());
            match self.below(6) {
                0 => bytes.truncate(at),
                1 => bytes.extend(self.bytes(40)),
                2 => bytes[at] = [0, 1, 0x7f, 0x80, 0xff][self.below(5)],
                _ => bytes[at] = self.next() as u8,
            }
        }
    }
}

fn rounds() -> u64 {
    let wanted = std::env::var("ROUNDS").ok();
    wanted.map_or(1, |text| text.parse().expect("ROUNDS is a number"))
}

/// Runs a test with several numbers to begin with.
fn with_numbers(count: u64, test: impl Fn(&mut Random)) {
    for number in 1..=count * rounds() {
        test(&mut Random(number.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
    }
}

fn addresses(random: &mut Random) -> (IpAddr, IpAddr) {
    if random.one_in(2) {
        (Ipv4Addr([10, 0, 2, 1]).into(), Ipv4Addr([10, 0, 2, 2]).into())
    } else {
        let end = |last| {
            let mut bytes = [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            bytes[15] = last;
            IpAddr::from(Ipv6Addr(bytes))
        };
        (end(1), end(2))
    }
}

/// Any segment between two ports, with numbers near those that would be right.
fn segment(random: &mut Random, ports: (u16, u16), near: (Seq, Seq)) -> Segment {
    let distance = [0, 1, 1460, 70_000, 5_000_000, u32::MAX as usize][random.below(6)];
    let mut any = |seq: Seq| match random.below(3) {
        0 => seq,
        1 => seq.after(random.below(distance + 1)),
        _ => seq.before(random.below(distance + 1)),
    };
    let (seq, ack) = (any(near.0), any(near.1));
    let mut segment = Segment::new(ports.0, ports.1, seq);
    segment.ack = (!random.one_in(4)).then_some(ack);
    segment.is_syn = random.one_in(6);
    segment.is_fin = random.one_in(6);
    segment.is_reset = random.one_in(8);
    segment.window = [0, 1, 500, u16::MAX][random.below(4)];
    segment.max_size = random.one_in(2).then(|| random.next() as u16);
    // Reading a segment never gives more.
    segment.scale = random.one_in(2).then(|| random.below(15) as u8);
    segment.can_select = random.one_in(2);
    segment.payload = random.bytes(1460);
    segment
}

#[test]
fn packets_can_be_anything() {
    with_numbers(60, |random| {
        let mut parcels = Parcels::new();
        for round in 0..400 {
            let (from, to) = addresses(random);
            let content = match random.below(3) {
                0 => Content::Icmp(random.bytes(200)),
                1 => Content::Tcp(segment(random, (1, 2), (Seq(5), Seq(6)))),
                _ => Content::Udp { from: 1, to: 2, payload: random.bytes(4000) },
            };
            let packet = Packet::new(from, to, content);
            let mtu = [SMALLEST_MTU, MAX_PACKET][random.below(2)];
            for mut bytes in packet.to_bytes(random.next() as u32 % 8, mtu) {
                random.damage(&mut bytes);
                if let Some(Parsed::Part(part)) = Packet::parse(&bytes, 3) {
                    parcels.add(part, round * 100);
                }
                let _ = Quoted::parse(&bytes, 3).map(|quoted| quoted.ports());
            }
            let _ = Packet::parse(&random.bytes(100), 3);
        }
    });
}

#[test]
fn messages_can_be_anything() {
    with_numbers(40, |random| {
        let mac = MacAddr([2, 0, 0, 0, 0, 1]);
        let mut client = Client::new();
        let mut now = 0;
        let mut offer = Vec::new();
        for _ in 0..2000 {
            now += random.next() % 5000;
            let number = random.next() as u32;
            let is_taken = random.one_in(5);
            for action in client.step(now, !random.one_in(200), mac, || number, || is_taken) {
                if let dhcp::Action::Send(_, _, bytes) = action {
                    offer = bytes;
                }
            }
            // An answer is almost the question: another first byte, an address, and a type.
            let mut answer = offer.clone();
            if answer.len() > 243 {
                answer[0] = 2;
                answer[16..20].copy_from_slice(&[10, 0, 2, 15]);
                answer.truncate(240);
                let kind = [2, 5, 6][random.below(3)];
                let lease = [0, 1, 60, u32::MAX][random.below(4)].to_be_bytes();
                answer.extend([53, 1, kind, 54, 4, 10, 0, 2, 2, 1, 4, 255, 255, 255, 0, 51, 4]);
                answer.extend(lease);
                answer.push(255);
                if random.one_in(2) {
                    random.damage(&mut answer);
                }
            }
            client.receive(Ipv4Addr([10, 0, 2, 2]), &answer, mac, now);
            let _ = (client.deadline(), client.ends_at(), client.status());

            let mut message = random.bytes(120);
            if let Some(kind) = message.first_mut() {
                *kind = 130 + random.below(7) as u8;
            }
            let _ = Message::parse(&message);
        }
    });
}

#[test]
fn rules_can_be_anything() {
    let words = [
        "default", "deny", "allow", "limit", "reject", "tcp", "udp", "any", "from", "to", "on", "22",
        "0", "65535", "65536", "1-2", "9-", ",", "10.0.0.0/8", "::/0", "fe80::1/129", "eth0", "#", "\n",
        "\n", "é",
    ];
    with_numbers(20_000, |random| {
        let count = random.below(16);
        let text: Vec<&str> = (0..count).map(|_| words[random.below(words.len())]).collect();
        let separator = [" ", ""][usize::from(random.one_in(8))];
        let Some(plan) = Plan::parse(&text.join(separator)) else {
            return;
        };
        let mut firewall = Firewall::new();
        firewall.change(plan);
        // What it says about itself are rules again, and the same ones.
        let shown = firewall.describe(0);
        let mut again = Firewall::new();
        again.change(Plan::parse(&shown).expect("its own words"));
        assert_eq!(again.describe(0), shown);
    });
}

/// One end of a connection, and what its program has done.
struct End {
    connection: Connection,
    written: usize,
    read: Vec<u8>,
    has_finished: bool,
}

/// Two ends, and a network between them that loses, repeats, delays, and mixes up segments.
struct Network {
    ends: [End; 2],
    /// When a segment arrives, where, and which.
    under_way: Vec<(u64, usize, Segment)>,
    now: u64,
    /// One of so many segments has an accident. 0 is for none.
    trouble: usize,
}

const AMOUNT: usize = 400_000;

fn pattern(end: usize, position: usize) -> u8 {
    (position * (7 + end) + position / 251) as u8
}

impl Network {
    fn new(random: &mut Random, trouble: usize) -> Self {
        // Near the end of the numbers, so that they wrap around.
        let mut first = || Seq(u32::MAX.wrapping_sub(random.below(300_000) as u32));
        let mut client = Connection::open((1000, 80), first(), 1460);
        let mut request = None;
        client.transmit(0, |segment| request = Some(segment));
        let request = request.expect("a request");
        let server = Connection::accept(&request, first(), 1460);
        let end = |connection| End {
            connection,
            written: 0,
            read: Vec::new(),
            has_finished: false,
        };
        Self {
            ends: [end(client), end(server)],
            under_way: Vec::new(),
            now: 0,
            trouble,
        }
    }

    fn step(&mut self, random: &mut Random) {
        self.now += 5;
        let now = self.now;
        let (due, later) = std::mem::take(&mut self.under_way)
            .into_iter()
            .partition(|(time, ..)| *time <= now);
        self.under_way = later;
        for (_, to, segment) in due {
            self.ends[to].connection.receive(&segment, now);
        }
        for index in 0..2 {
            let end = &mut self.ends[index];
            if end.connection.is_open() && end.written < AMOUNT && !random.one_in(4) {
                let count = random.below(60_000).min(AMOUNT - end.written);
                let data: Vec<u8> = (end.written..end.written + count)
                    .map(|position| pattern(index, position))
                    .collect();
                end.written += end.connection.write(&data).unwrap_or(0);
            }
            if end.written == AMOUNT && !end.has_finished {
                end.has_finished = true;
                end.connection.finish();
            }
            // Programs do not always read, so windows close, too.
            if random.one_in(3) {
                let mut buffer = vec![0; random.below(100_000)];
                let count = end.connection.read(&mut buffer, false).unwrap_or(0);
                end.read.extend(&buffer[..count]);
            }
            let (trouble, under_way) = (self.trouble, &mut self.under_way);
            end.connection.transmit(now, |segment| {
                let mut has_accident = || trouble > 0 && random.one_in(trouble);
                if has_accident() {
                    return;
                }
                if has_accident() {
                    under_way.push((now + 5, 1 - index, segment.clone()));
                }
                let delay = if has_accident() { 90 } else { 10 };
                under_way.push((now + delay, 1 - index, segment));
            });
        }
    }

    fn is_done(&self) -> bool {
        self.ends.iter().all(|end| end.read.len() >= AMOUNT && end.connection.has_ended())
    }
}

fn check_transfer(random: &mut Random, trouble: usize) {
    let mut network = Network::new(random, trouble);
    while !network.is_done() {
        network.step(random);
        let errors = network.ends.each_ref().map(|end| end.connection.has_error());
        assert_eq!(errors, [false; 2], "after {} ms", network.now);
        assert!(network.now < 1_800_000, "it takes too long with trouble {trouble}");
    }
    for index in 0..2 {
        let read = &network.ends[1 - index].read;
        assert_eq!(read.len(), AMOUNT);
        let is_same = read.iter().enumerate().all(|(position, byte)| *byte == pattern(index, position));
        assert!(is_same, "other data than was sent, with trouble {trouble}");
    }
}

#[test]
fn everything_arrives() {
    with_numbers(6, |random| [0, 100, 20, 8].map(|trouble| check_transfer(random, trouble)).into_iter().collect());
}

/// Somebody who knows the ports and almost the numbers may break a connection, but neither stop the
/// kernel nor leave it without an end.
#[test]
fn strangers_in_a_connection() {
    with_numbers(400, |random| {
        let mut network = Network::new(random, 30);
        let mut near = [(Seq(0), Seq(0)); 2];
        for _ in 0..random.below(200) {
            network.step(random);
            for (_, to, segment) in &network.under_way {
                near[*to] = (segment.seq, segment.ack.unwrap_or(segment.seq));
            }
            let to = random.below(2);
            let ports = [(80, 1000), (1000, 80)][to];
            let segment = segment(random, ports, near[to]);
            let connection = &mut network.ends[to].connection;
            let _ = connection.yields_to(&segment);
            connection.receive(&segment, network.now);
        }
        for end in &mut network.ends {
            let connection = &mut end.connection;
            let mut now = network.now;
            connection.abort();
            connection.close(now);
            while !connection.is_over() {
                now += 1000;
                connection.transmit(now, |_| {});
                assert!(now < network.now + 3_600_000, "{:?} for ever", connection.state());
            }
        }
    });
}

#[test]
fn nobody_answers() {
    let mut connection = Connection::open((1, 2), Seq(7), 1460);
    let (mut now, mut attempts) = (0, 0);
    while connection.state() != State::Closed {
        connection.transmit(now, |_| attempts += 1);
        now = connection.deadline().unwrap_or(now);
    }
    assert_eq!(connection.take_error(), Some(SocketError::TimedOut));
    assert!(attempts > 3 && now > 60_000, "{attempts} attempts in {now} ms");
}
