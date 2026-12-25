//! The lowest layer: who is at the other side, and packets that nobody else can read or change
//! (RFC 4253). It only turns bytes into messages and back, and never waits.

use std::{
    collections::VecDeque,
    io::{self, Read},
};

use graviola::{
    aead::AesGcm,
    hashing::{Hash, HashContext, Sha256},
    key_agreement::{mlkem768, x25519},
};

use crate::{
    keys::{PublicKey, SIGNATURES},
    wire::{Error, Put, Reader, Result, forget, random},
};

pub mod message {
    pub const DISCONNECT: u8 = 1;
    pub const IGNORE: u8 = 2;
    pub const UNIMPLEMENTED: u8 = 3;
    pub const DEBUG: u8 = 4;
    pub const SERVICE_REQUEST: u8 = 5;
    pub const SERVICE_ACCEPT: u8 = 6;
    pub const EXT_INFO: u8 = 7;
    pub const KEXINIT: u8 = 20;
    pub const NEWKEYS: u8 = 21;
    pub const KEX_INIT: u8 = 30;
    pub const KEX_REPLY: u8 = 31;
    pub const USERAUTH_REQUEST: u8 = 50;
    pub const USERAUTH_FAILURE: u8 = 51;
    pub const USERAUTH_SUCCESS: u8 = 52;
    pub const USERAUTH_BANNER: u8 = 53;
    /// `PK_OK`, `PASSWD_CHANGEREQ`, or `INFO_REQUEST`, according to the way.
    pub const USERAUTH_60: u8 = 60;
    pub const USERAUTH_INFO_RESPONSE: u8 = 61;
}
use message as msg;

/// What this side calls itself. Some programs decide by the name what works.
const VERSION: &str = "SSH-2.0-OpenSSH_9.9_Ristux";
const HYBRID: &str = "mlkem768x25519-sha256";
const CURVE: &str = "curve25519-sha256";
/// How keys are agreed on, the best first. The second one also holds against quantum computers.
const EXCHANGES: [&str; 3] = [HYBRID, CURVE, "curve25519-sha256@libssh.org"];
const CIPHERS: [&str; 2] = ["aes256-gcm@openssh.com", "aes128-gcm@openssh.com"];
/// They are not used, because the ciphers protect against changes themselves.
const CHECKS: &str = "hmac-sha2-256-etm@openssh.com,hmac-sha2-512-etm@openssh.com,hmac-sha2-256";
/// Both say so if they are safe against packets that somebody has left out ("Terrapin").
const STRICT: [&str; 2] = [
    "kex-strict-c-v00@openssh.com",
    "kex-strict-s-v00@openssh.com",
];
const TELLS_MORE: &str = "ext-info-c";

const LONGEST_PACKET: usize = 256 << 10;
const LONGEST_LINE: usize = 255;
/// Lines that a server can send before its version.
const MOST_LINES: usize = 50;
const TAG: usize = 16;
/// New keys come after this much, long before one could learn something from it.
const MOST_BYTES: u64 = 1 << 30;
/// Data that waits for the network. More would only use memory.
const MOST_OUTPUT: usize = 256 << 10;
/// What may wait for new keys, in messages.
const MOST_WAITING: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Client,
    Server,
}

/// The computer that a server is, which can be in another process.
pub trait Identity {
    fn keys(&self) -> Vec<PublicKey>;
    /// Signs in one of the ways of the key.
    fn sign(&mut self, key: &PublicKey, way: &str, data: &[u8]) -> Result<Vec<u8>>;
}

/// What a client thinks about the computer at the other side.
pub type Check = Box<dyn FnMut(&PublicKey) -> Result<()>>;

pub enum Side {
    Client {
        check: Check,
        /// The kinds of keys that are known for this server, which come first.
        kinds: Vec<String>,
    },
    Server(Box<dyn Identity>),
}

struct Keys {
    cipher: AesGcm,
    nonce: [u8; 12],
}

impl Keys {
    fn next_nonce(&mut self) -> [u8; 12] {
        let now = self.nonce;
        let mut count = [0; 8];
        count.copy_from_slice(&now[4..]);
        self.nonce[4..].copy_from_slice(&u64::from_be_bytes(count).wrapping_add(1).to_be_bytes());
        now
    }
}

#[derive(Default)]
struct Direction {
    keys: Option<Keys>,
    sequence: u32,
    bytes: u64,
}

/// What each side can do, as it has said.
struct Offer {
    exchanges: String,
    host_keys: String,
    ciphers: [String; 2],
    is_guess_sent: bool,
}

enum Secret {
    Hybrid(mlkem768::DecapKey, x25519::PrivateKey),
    Curve(x25519::PrivateKey),
}

/// A change of keys on its way.
struct Exchange {
    /// The first messages of both, which are signed.
    ours: Vec<u8>,
    theirs: Vec<u8>,
    way: &'static str,
    host_key: &'static str,
    /// From the client to the server, and back.
    ciphers: [&'static str; 2],
    skips_next: bool,
    secret: Option<Secret>,
    init: Vec<u8>,
    /// Those that come into use after `NEWKEYS` of the other side.
    next: Option<Keys>,
}

pub struct Transport {
    side: Side,
    input: Vec<u8>,
    /// Where `receive_from` reads to, so that it is not cleared each time.
    buffer: Vec<u8>,
    /// How much of the input was used.
    used: usize,
    output: Vec<u8>,
    their_version: Option<String>,
    lines: usize,
    receiving: Direction,
    sending: Direction,
    /// Our first message of a change, until that of the other side comes.
    offered: Option<Vec<u8>>,
    exchange: Option<Exchange>,
    session: Option<[u8; 32]>,
    host_key: Option<PublicKey>,
    is_strict: bool,
    /// Whether the client wants to know which signatures we take.
    tells_more: bool,
    waiting: VecDeque<Vec<u8>>,
}

/// The first of ours, or of theirs if they are the client, that both know.
fn choose(
    ours: &[&'static str],
    theirs: &str,
    role: Role,
    what: &'static str,
) -> Result<&'static str> {
    let own = |name: &str| ours.iter().find(|own| **own == name).copied();
    let found = match role {
        Role::Client => ours
            .iter()
            .copied()
            .find(|own| theirs.split(',').any(|name| name == *own)),
        Role::Server => theirs.split(',').find_map(own),
    };
    found.ok_or_else(|| Error::NothingInCommon(what, theirs.chars().take(300).collect()))
}

fn signature_ways(kind: &str) -> &'static [&'static str] {
    match kind {
        crate::keys::ED25519 => &SIGNATURES[..1],
        crate::keys::P256_NAME => &SIGNATURES[1..2],
        _ => &SIGNATURES[2..],
    }
}

impl Transport {
    pub fn new(side: Side) -> Result<Self> {
        let mut transport = Self {
            side,
            input: Vec::new(),
            buffer: Vec::new(),
            used: 0,
            output: format!("{VERSION}\r\n").into_bytes(),
            their_version: None,
            lines: 0,
            receiving: Direction::default(),
            sending: Direction::default(),
            offered: None,
            exchange: None,
            session: None,
            host_key: None,
            is_strict: false,
            tells_more: false,
            waiting: VecDeque::new(),
        };
        transport.offer()?;
        Ok(transport)
    }

    pub fn role(&self) -> Role {
        match self.side {
            Side::Client { .. } => Role::Client,
            Side::Server(_) => Role::Server,
        }
    }

    /// What identifies this connection, after the first keys.
    pub fn session(&self) -> Option<&[u8; 32]> {
        self.session.as_ref()
    }

    pub fn their_version(&self) -> &str {
        self.their_version.as_deref().unwrap_or_default()
    }

    /// Whether messages go out at once, and there are not many bytes that wait already.
    pub fn has_room(&self) -> bool {
        self.offered.is_none()
            && self.exchange.is_none()
            && self.session.is_some()
            && self.output.len() < MOST_OUTPUT
    }

    /// The bytes that have to be sent. The caller removes those that are gone.
    pub fn output(&mut self) -> &mut Vec<u8> {
        &mut self.output
    }

    /// Takes what somebody has sent, as much as one call gives. Nothing means the end.
    pub fn receive_from(&mut self, source: &mut impl Read) -> io::Result<usize> {
        let mut buffer = std::mem::take(&mut self.buffer);
        buffer.resize(64 << 10, 0);
        let result = source.read(&mut buffer);
        if let Ok(count) = result {
            self.receive(&buffer[..count]);
        }
        self.buffer = buffer;
        result
    }

    pub fn receive(&mut self, bytes: &[u8]) {
        if self.used > 0 {
            self.input.drain(..self.used);
            self.used = 0;
        }
        self.input.extend(bytes);
    }

    // Packets

    /// Sends a message, or keeps it until there are new keys.
    pub fn send(&mut self, payload: Vec<u8>) -> Result<()> {
        if self.offered.is_some() || self.exchange.is_some() || self.session.is_none() {
            if self.waiting.len() >= MOST_WAITING {
                return Err(Error::Protocol("new keys do not come"));
            }
            self.waiting.push_back(payload);
            return Ok(());
        }
        self.write_packet(&payload)?;
        if self.sending.bytes > MOST_BYTES || self.receiving.bytes > MOST_BYTES {
            self.offer()?;
        }
        Ok(())
    }

    fn write_packet(&mut self, payload: &[u8]) -> Result<()> {
        let direction = &mut self.sending;
        let (block, extra) = if direction.keys.is_some() {
            (16, 1)
        } else {
            (8, 5)
        };
        // At least four bytes, so that the whole fits the blocks
        let mut padding = block - (payload.len() + extra) % block;
        if padding < 4 {
            padding += block;
        }
        let len = 1 + payload.len() + padding;
        let start = self.output.len();
        self.output.put_u32(len as u32);
        self.output.push(padding as u8);
        self.output.extend(payload);
        self.output.extend(&random::<32>()?[..padding]);
        if let Some(keys) = &mut direction.keys {
            let nonce = keys.next_nonce();
            let mut tag = [0; TAG];
            let (head, body) = self.output[start..].split_at_mut(4);
            keys.cipher.encrypt(&nonce, head, body, &mut tag);
            self.output.extend(tag);
        }
        direction.sequence = direction.sequence.wrapping_add(1);
        direction.bytes += len as u64;
        Ok(())
    }

    /// The next message that has arrived completely.
    fn read_packet(&mut self) -> Result<Option<Vec<u8>>> {
        let input = &mut self.input[self.used..];
        let Some(head) = input.first_chunk::<4>().copied() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(head) as usize;
        let direction = &mut self.receiving;
        let (block, extra, tag) = if direction.keys.is_some() {
            (16, 0, TAG)
        } else {
            (8, 4, 0)
        };
        if len < 5 || len > LONGEST_PACKET || (len + extra) % block != 0 {
            return Err(Error::Protocol("a packet has an impossible length"));
        }
        let whole = 4 + len + tag;
        if input.len() < whole {
            return Ok(None);
        }
        let (body, tag) = input[4..whole].split_at_mut(len);
        if let Some(keys) = &mut direction.keys {
            let nonce = keys.next_nonce();
            let result = keys.cipher.decrypt(&nonce, &head, body, tag);
            result.map_err(|_| Error::Protocol("a packet was changed on its way"))?;
        }
        let padding = usize::from(body[0]);
        if padding < 4 || padding + 2 > len {
            return Err(Error::Protocol("a packet has an impossible length"));
        }
        let payload = body[1..len - padding].to_vec();
        self.used += whole;
        direction.sequence = direction.sequence.wrapping_add(1);
        direction.bytes += len as u64;
        Ok(Some(payload))
    }

    /// Reads the line that says which version the other side has.
    fn read_version(&mut self) -> Result<bool> {
        loop {
            let input = &self.input[self.used..];
            let end = input.iter().position(|byte| *byte == b'\n');
            let Some(end) = end.filter(|end| *end <= LONGEST_LINE) else {
                return match input.len() > LONGEST_LINE {
                    true => Err(Error::Protocol("this is no SSH")),
                    false => Ok(false),
                };
            };
            let line = &input[..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let line = String::from_utf8_lossy(line).into_owned();
            self.used += end + 1;
            if line.starts_with("SSH-") {
                if !line.starts_with("SSH-2.0-") && !line.starts_with("SSH-1.99-") {
                    return Err(Error::Protocol("its version is too old"));
                }
                self.their_version = Some(line);
                return Ok(true);
            }
            self.lines += 1;
            if self.role() == Role::Server || self.lines > MOST_LINES {
                return Err(Error::Protocol("this is no SSH"));
            }
        }
    }

    /// The next message for the layers above.
    pub fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.their_version.is_none() && !self.read_version()? {
            return Ok(None);
        }
        while let Some(payload) = self.read_packet()? {
            let kind = *payload
                .first()
                .ok_or(Error::Protocol("a message is empty"))?;
            // Until the first keys are in use, nothing else may come between.
            let is_first = self.receiving.keys.is_none();
            let is_exchange = (msg::KEXINIT..=msg::KEX_REPLY).contains(&kind);
            let was_offered = self.exchange.is_some();
            if is_first && self.is_strict && !is_exchange && kind != msg::DISCONNECT {
                return Err(Error::Protocol("a message does not belong here"));
            }
            match kind {
                msg::DISCONNECT => {
                    let mut reader = Reader(&payload[1..]);
                    let _ = reader.u32();
                    let why =
                        String::from_utf8_lossy(reader.bytes().unwrap_or_default()).into_owned();
                    return Err(Error::Disconnected(why.replace(char::is_control, " ")));
                }
                msg::IGNORE | msg::DEBUG | msg::UNIMPLEMENTED => {}
                msg::KEXINIT => self.start_exchange(payload)?,
                msg::KEX_INIT | msg::KEX_REPLY | msg::NEWKEYS if was_offered => {
                    self.go_on_with_exchange(kind, &payload[1..])?;
                }
                _ if is_exchange => return Err(Error::Protocol("a message does not belong here")),
                _ if is_first => return Err(Error::Protocol("a message came before the keys")),
                _ => return Ok(Some(payload)),
            }
        }
        Ok(None)
    }

    /// Tells the other side that a message is not known here.
    pub fn refuse_last(&mut self) -> Result<()> {
        let mut payload = vec![msg::UNIMPLEMENTED];
        payload.put_u32(self.receiving.sequence.wrapping_sub(1));
        self.send(payload)
    }

    pub fn disconnect(&mut self, code: u32, why: &str) -> Result<()> {
        let mut payload = vec![msg::DISCONNECT];
        payload.put_u32(code);
        payload.put_text(why);
        payload.put_text("");
        self.write_packet(&payload)
    }

    // Keys

    fn host_key_ways(&self) -> Vec<&'static str> {
        let of = |kinds: &mut dyn Iterator<Item = String>| {
            let mut ways: Vec<&'static str> = Vec::new();
            for kind in kinds {
                ways.extend(
                    signature_ways(&kind)
                        .iter()
                        .filter(|way| !ways.contains(way))
                        .collect::<Vec<_>>(),
                );
            }
            ways
        };
        match &self.side {
            Side::Server(identity) => {
                of(&mut identity.keys().iter().map(|key| key.kind().to_owned()))
            }
            Side::Client { kinds, .. } => {
                let all = [
                    crate::keys::ED25519,
                    crate::keys::P256_NAME,
                    crate::keys::RSA,
                ];
                let known = all
                    .iter()
                    .filter(|kind| kinds.iter().any(|own| own == **kind));
                let others = all
                    .iter()
                    .filter(|kind| !kinds.iter().any(|own| own == **kind));
                of(&mut known.chain(others).map(|kind| (*kind).to_owned()))
            }
        }
    }

    /// Says what this side can do, which starts a change of keys.
    fn offer(&mut self) -> Result<()> {
        if self.offered.is_some() || self.exchange.is_some() {
            return Ok(());
        }
        let mut exchanges = EXCHANGES.to_vec();
        if self.session.is_none() {
            match self.role() {
                Role::Client => exchanges.extend([TELLS_MORE, STRICT[0]]),
                Role::Server => exchanges.push(STRICT[1]),
            }
        }
        let ciphers = CIPHERS.join(",");
        let mut payload = vec![msg::KEXINIT];
        payload.extend(random::<16>()?);
        for names in [
            &exchanges.join(",") as &str,
            &self.host_key_ways().join(","),
            &ciphers,
            &ciphers,
            CHECKS,
            CHECKS,
            "none",
            "none",
            "",
            "",
        ] {
            payload.put_text(names);
        }
        payload.put_bool(false);
        payload.put_u32(0);
        self.write_packet(&payload)?;
        self.offered = Some(payload);
        Ok(())
    }

    fn start_exchange(&mut self, theirs: Vec<u8>) -> Result<()> {
        if self.exchange.is_some() {
            return Err(Error::Protocol("two changes of keys at once"));
        }
        let role = self.role();
        let mut reader = Reader(&theirs[1..]);
        reader.take(16)?;
        let mut next = || reader.text().map(str::to_owned);
        let offer = Offer {
            exchanges: next()?,
            host_keys: next()?,
            ciphers: [next()?, next()?],
            is_guess_sent: {
                for _ in 0..6 {
                    next()?;
                }
                reader.bool()?
            },
        };
        let has = |name: &str| offer.exchanges.split(',').any(|own| own == name);
        if self.session.is_none() {
            self.is_strict = has(STRICT[usize::from(role == Role::Client)]);
            self.tells_more = has(TELLS_MORE);
            // It must be the very first packet then.
            if self.is_strict && self.receiving.sequence != 1 {
                return Err(Error::Protocol("a message came before the keys"));
            }
        }
        self.offer()?;
        let way = choose(&EXCHANGES, &offer.exchanges, role, "key exchange method")?;
        let host_key = choose(
            &self.host_key_ways(),
            &offer.host_keys,
            role,
            "host key type",
        )?;
        let cipher = |at: usize| choose(&CIPHERS, &offer.ciphers[at], role, "cipher");
        let ciphers = [cipher(0)?, cipher(1)?];
        let guess = (
            offer.exchanges.split(',').next(),
            offer.host_keys.split(',').next(),
        );
        let is_right = guess == (Some(way), Some(host_key)) && way == EXCHANGES[0];
        let mut exchange = Exchange {
            ours: self.offered.take().unwrap_or_default(),
            theirs,
            way,
            host_key,
            ciphers,
            skips_next: offer.is_guess_sent && !is_right,
            secret: None,
            init: Vec::new(),
            next: None,
        };
        if role == Role::Client {
            const FAILED: Error = Error::Protocol("cannot make keys");
            let own = x25519::PrivateKey::new_random().map_err(|_| FAILED)?;
            let public = own.public_key().as_bytes();
            exchange.secret = Some(if way == HYBRID {
                let quantum = mlkem768::DecapKey::generate().map_err(|_| FAILED)?;
                exchange.init.extend(quantum.encapsulation_key().as_bytes());
                Secret::Hybrid(quantum, own)
            } else {
                Secret::Curve(own)
            });
            exchange.init.extend(public);
            let mut payload = vec![msg::KEX_INIT];
            payload.put_bytes(&exchange.init);
            self.write_packet(&payload)?;
        }
        self.exchange = Some(exchange);
        Ok(())
    }

    fn go_on_with_exchange(&mut self, kind: u8, data: &[u8]) -> Result<()> {
        let role = self.role();
        let Some(mut exchange) = self.exchange.take() else {
            return Ok(());
        };
        if std::mem::take(&mut exchange.skips_next) {
            self.exchange = Some(exchange);
            return Ok(());
        }
        match (kind, role) {
            (msg::KEX_INIT, Role::Server) if exchange.next.is_none() => {
                self.answer_exchange(exchange, data)
            }
            (msg::KEX_REPLY, Role::Client) if exchange.next.is_none() => {
                self.check_exchange(exchange, data)
            }
            (msg::NEWKEYS, _) if exchange.next.is_some() => {
                self.receiving.keys = exchange.next.take();
                self.receiving.bytes = 0;
                if self.is_strict {
                    self.receiving.sequence = 0;
                }
                while let Some(payload) = self.waiting.pop_front() {
                    self.write_packet(&payload)?;
                }
                Ok(())
            }
            _ => Err(Error::Protocol("a message does not belong here")),
        }
    }

    /// The server's part: it takes the key of the client, and proves who it is.
    fn answer_exchange(&mut self, exchange: Exchange, data: &[u8]) -> Result<()> {
        const BAD: Error = Error::Protocol("a key makes no sense");
        let init = Reader(data).bytes()?;
        let own = x25519::PrivateKey::new_random().map_err(|_| BAD)?;
        let mut reply = Vec::new();
        let mut secret = Vec::new();
        let theirs = if exchange.way == HYBRID {
            let (quantum, theirs) = init.split_first_chunk::<1184>().ok_or(BAD)?;
            let quantum = mlkem768::EncapKey::from_bytes(quantum).map_err(|_| BAD)?;
            let (shared, sealed) = quantum.encaps().map_err(|_| BAD)?;
            secret.extend(shared.as_ref());
            reply.extend(sealed.as_ref());
            theirs
        } else {
            init
        };
        let theirs = x25519::PublicKey::try_from_slice(theirs).map_err(|_| BAD)?;
        reply.extend(own.public_key().as_bytes());
        // This also refuses keys for which the result is known to everybody.
        secret.extend(own.diffie_hellman(&theirs).map_err(|_| BAD)?.0);

        let Side::Server(identity) = &mut self.side else {
            return Err(BAD);
        };
        let keys = identity.keys();
        let key = keys
            .iter()
            .find(|key| key.signatures().contains(&exchange.host_key))
            .ok_or(BAD)?;
        let (shared, hash) = finish(
            &exchange,
            Role::Server,
            self.their_version.as_deref().unwrap_or(""),
            key,
            init,
            &reply,
            &mut secret,
        );
        let signature = identity.sign(key, exchange.host_key, &hash)?;
        let mut payload = vec![msg::KEX_REPLY];
        payload.put_bytes(key.blob());
        payload.put_bytes(&reply);
        payload.put_bytes(&signature);
        self.write_packet(&payload)?;
        self.use_keys(exchange, shared, hash)
    }

    /// The client's part: it checks who the server is.
    fn check_exchange(&mut self, mut exchange: Exchange, data: &[u8]) -> Result<()> {
        const BAD: Error = Error::Protocol("a key makes no sense");
        let mut reader = Reader(data);
        let (key, reply, signature) = (reader.bytes()?, reader.bytes()?, reader.bytes()?);
        let key = PublicKey::parse(key)?;
        let mut secret = Vec::new();
        let (own, theirs) = match exchange.secret.take().ok_or(BAD)? {
            Secret::Hybrid(quantum, own) => {
                let (sealed, theirs) = reply.split_first_chunk::<1088>().ok_or(BAD)?;
                secret.extend(
                    quantum
                        .decaps(&mlkem768::Ciphertext::from(*sealed))
                        .as_ref(),
                );
                (own, theirs)
            }
            Secret::Curve(own) => (own, reply),
        };
        let theirs = x25519::PublicKey::try_from_slice(theirs).map_err(|_| BAD)?;
        secret.extend(own.diffie_hellman(&theirs).map_err(|_| BAD)?.0);
        let init = std::mem::take(&mut exchange.init);
        let (shared, hash) = finish(
            &exchange,
            Role::Client,
            self.their_version.as_deref().unwrap_or(""),
            &key,
            &init,
            reply,
            &mut secret,
        );
        key.verify(exchange.host_key, signature, &hash)?;
        match &self.host_key {
            Some(known) if *known == key => {}
            Some(_) => return Err(Error::Protocol("the server has become another one")),
            None => {
                if let Side::Client { check, .. } = &mut self.side {
                    check(&key)?;
                }
                self.host_key = Some(key);
            }
        }
        self.use_keys(exchange, shared, hash)
    }

    /// Makes the keys for both directions. Ours is used at once.
    fn use_keys(
        &mut self,
        mut exchange: Exchange,
        mut shared: Vec<u8>,
        hash: [u8; 32],
    ) -> Result<()> {
        let session = *self.session.get_or_insert(hash);
        let derive = |letter: u8| {
            let mut context = Sha256::new();
            for part in [&shared[..], &hash, &[letter], &session] {
                context.update(part);
            }
            let mut key = [0; 32];
            key.copy_from_slice(context.finish().as_ref());
            key
        };
        // A, C, and E are for the client, and the others for the server.
        let make = |name: &str, letters: [u8; 2]| {
            let (mut key, start) = (derive(letters[1]), derive(letters[0]));
            let len = if name == CIPHERS[0] { 32 } else { 16 };
            let mut nonce = [0; 12];
            nonce.copy_from_slice(&start[..12]);
            let keys = Keys {
                cipher: AesGcm::new(&key[..len]),
                nonce,
            };
            forget(&mut key);
            keys
        };
        let from_client = make(exchange.ciphers[0], [b'A', b'C']);
        let from_server = make(exchange.ciphers[1], [b'B', b'D']);
        forget(&mut shared);
        let (ours, theirs) = match self.role() {
            Role::Client => (from_client, from_server),
            Role::Server => (from_server, from_client),
        };
        self.write_packet(&[msg::NEWKEYS])?;
        let was_first = self.sending.keys.is_none();
        self.sending.keys = Some(ours);
        self.sending.bytes = 0;
        if self.is_strict {
            self.sending.sequence = 0;
        }
        exchange.next = Some(theirs);
        self.exchange = Some(exchange);
        if was_first && self.role() == Role::Server && self.tells_more {
            let mut payload = vec![msg::EXT_INFO];
            payload.put_u32(1);
            payload.put_text("server-sig-algs");
            payload.put_text(&SIGNATURES.join(","));
            self.write_packet(&payload)?;
        }
        Ok(())
    }
}

/// The secret as it goes into the keys, and the hash of all that was said.
fn finish(
    exchange: &Exchange,
    role: Role,
    their_version: &str,
    key: &PublicKey,
    init: &[u8],
    reply: &[u8],
    secret: &mut [u8],
) -> (Vec<u8>, [u8; 32]) {
    let mut shared = Vec::new();
    if exchange.way == HYBRID {
        shared.put_bytes(Sha256::hash(secret).as_ref());
    } else {
        shared.put_number(secret);
    }
    forget(secret);
    let (client, server) = match role {
        Role::Client => ((VERSION, &exchange.ours), (their_version, &exchange.theirs)),
        Role::Server => ((their_version, &exchange.theirs), (VERSION, &exchange.ours)),
    };
    let mut data = Vec::new();
    data.put_text(client.0);
    data.put_text(server.0);
    data.put_bytes(client.1);
    data.put_bytes(server.1);
    data.put_bytes(key.blob());
    data.put_bytes(init);
    data.put_bytes(reply);
    data.extend(&shared);
    let mut hash = [0; 32];
    hash.copy_from_slice(Sha256::hash(&data).as_ref());
    (shared, hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::PrivateKey;

    struct Host(PrivateKey);

    impl Identity for Host {
        fn keys(&self) -> Vec<PublicKey> {
            vec![self.0.public.clone()]
        }

        fn sign(&mut self, _: &PublicKey, way: &str, data: &[u8]) -> Result<Vec<u8>> {
            self.0.sign(way, data)
        }
    }

    fn pair(check: Check) -> (Transport, Transport) {
        let kinds = Vec::new();
        let host = Host(PrivateKey::generate("").unwrap());
        let client = Transport::new(Side::Client { check, kinds }).unwrap();
        (
            client,
            Transport::new(Side::Server(Box::new(host))).unwrap(),
        )
    }

    /// Lets both talk, some bytes at a time, and gives what each has received.
    fn talk(client: &mut Transport, server: &mut Transport) -> Result<[Vec<Vec<u8>>; 2]> {
        let mut got = [Vec::new(), Vec::new()];
        loop {
            let outputs = [
                std::mem::take(server.output()),
                std::mem::take(client.output()),
            ];
            if outputs.iter().all(Vec::is_empty) {
                return Ok(got);
            }
            for ((side, bytes), got) in [&mut *client, &mut *server]
                .into_iter()
                .zip(outputs)
                .zip(&mut got)
            {
                for part in bytes.chunks(701) {
                    side.receive(part);
                    while let Some(message) = side.next()? {
                        got.push(message);
                    }
                }
            }
        }
    }

    #[test]
    fn both_understand_each_other() {
        let (mut client, mut server) = pair(Box::new(|_| Ok(())));
        client.send(vec![90, 1]).unwrap();
        let [to_client, to_server] = talk(&mut client, &mut server).unwrap();
        assert_eq!(to_server, [[90, 1]]);
        assert_eq!(to_client[0][0], msg::EXT_INFO);
        assert_eq!(client.session(), server.session());
        assert!(client.session().is_some() && client.is_strict && server.is_strict);
        // New keys in the middle, asked for by both at once
        let session = client.session;
        client.offer().unwrap();
        server.offer().unwrap();
        client.send(vec![91; 40_000]).unwrap();
        server.send(vec![92; 3]).unwrap();
        let [to_client, to_server] = talk(&mut client, &mut server).unwrap();
        assert_eq!(
            (to_client, to_server),
            (vec![vec![92; 3]], vec![vec![91; 40_000]])
        );
        assert_eq!(client.session, session);
    }

    #[test]
    fn a_changed_packet_is_noticed() {
        let (mut client, mut server) = pair(Box::new(|_| Ok(())));
        talk(&mut client, &mut server).unwrap();
        client.send(b"\x5ahello".to_vec()).unwrap();
        let at = client.output().len() - 20;
        client.output()[at] ^= 1;
        assert!(talk(&mut client, &mut server).is_err());
    }

    #[test]
    fn somebody_in_between_is_noticed() {
        // The client does not know the key.
        let (mut client, mut server) = pair(Box::new(|_| Err(Error::Refused("no".into()))));
        assert!(matches!(
            talk(&mut client, &mut server),
            Err(Error::Refused(_))
        ));
        // Something else than the keys comes first.
        let (mut client, mut server) = pair(Box::new(|_| Ok(())));
        let version = client
            .output()
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap()
            + 1;
        let rest = client.output().split_off(version);
        client.write_packet(&[msg::IGNORE, 0, 0, 0, 0]).unwrap();
        client.output().extend(rest);
        assert!(matches!(
            talk(&mut client, &mut server),
            Err(Error::Protocol(_))
        ));
        // An older version is offered.
        let (mut client, mut server) = pair(Box::new(|_| Ok(())));
        let at = client
            .output()
            .windows(8)
            .position(|part| part == b"mlkem768")
            .unwrap();
        client.output()[at] = b'M';
        assert!(talk(&mut client, &mut server).is_err());
    }

    #[test]
    fn nonsense_is_refused() {
        let (_, mut server) = pair(Box::new(|_| Ok(())));
        server.receive(b"GET / HTTP/1.1\r\n");
        assert!(server.next().is_err());
        let (_, mut server) = pair(Box::new(|_| Ok(())));
        server.receive(&[b'x'; 300]);
        assert!(server.next().is_err());
        let (_, mut server) = pair(Box::new(|_| Ok(())));
        server.receive(b"SSH-2.0-x\r\n\xff\xff\xff\xff\x04");
        assert!(server.next().is_err());
    }
}
