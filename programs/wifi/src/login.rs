//! Proves to an access point that we know the password, without saying it (WPA2, IEEE 802.11i).
//!
//! Both sides know a key that comes from the password and the name of the network. Each sends a
//! random number, and both make the keys for this connection from all of that.

use aes::{
    Aes128,
    cipher::{Array, BlockCipherDecrypt, KeyInit},
};
use hmac::{Hmac, Mac};
use ristux_wireless::{frame::Address, intel::join::Key};
use sha1::Sha1;

/// What comes from the password and the name.
#[derive(Clone, Eq, PartialEq)]
pub struct Secret(pub [u8; 32]);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret")
    }
}

impl Secret {
    /// None if the password cannot be one: it has 8 to 63 letters, or 64 hexadecimal digits,
    /// which are the key itself.
    pub fn new(password: &str, name: &[u8]) -> Option<Self> {
        const TURNS: u32 = 4096;
        if password.len() == 64 {
            return Self::from_hex(password);
        }
        let is_usual = |byte: u8| (0x20..0x7f).contains(&byte);
        if !(8..=63).contains(&password.len()) || !password.bytes().all(is_usual) {
            return None;
        }
        let mut key = [0; 32];
        pbkdf2::pbkdf2_hmac::<Sha1>(password.as_bytes(), name, TURNS, &mut key);
        Some(Self(key))
    }

    pub fn from_hex(text: &str) -> Option<Self> {
        let digits = text.as_bytes();
        if digits.len() != 64 || !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let mut key = [0; 32];
        for (byte, pair) in key.iter_mut().zip(text.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(Self(key))
    }

    pub fn to_hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// The kinds of keys, in the flags of a message.
const VERSION: u16 = 0b111;
/// HMAC with SHA-1, and AES. The others are for the old WPA, or for newer ways to log in.
const AES_VERSION: u16 = 2;
const IS_PAIR: u16 = 1 << 3;
const INSTALL: u16 = 1 << 6;
const WANTS_ANSWER: u16 = 1 << 7;
const HAS_CODE: u16 = 1 << 8;
const IS_SECURE: u16 = 1 << 9;
const IS_ENCRYPTED: u16 = 1 << 12;

const HEADER: usize = 4;
const CODE: std::ops::Range<usize> = 81..97;
const LEAST: usize = 99;
const KEY_MESSAGE: u8 = 3;
const NEW_FORMAT: u8 = 2;

/// The keys for one connection: to check messages, to read keys in them, and for the frames.
#[derive(Clone)]
struct Keys {
    check: [u8; 16],
    read: [u8; 16],
    frames: [u8; 16],
}

/// A message with keys.
struct Message<'a> {
    flags: u16,
    counter: u64,
    number: [u8; 32],
    data: &'a [u8],
}

/// What to do after a message.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Reply {
    /// To send back, before the keys are used.
    pub message: Option<Vec<u8>>,
    pub keys: Vec<Key>,
    /// The access point knows that we know the password, and we know the same about it.
    pub is_done: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginError {
    /// It protects itself in another way than it said before. Somebody could be in between.
    Different,
    /// There is no key for frames to everybody.
    NoGroupKey,
}

/// One connection, from the first message on.
pub struct Login {
    secret: Secret,
    own: Address,
    access_point: Address,
    /// How the network protects itself, as its beacons say, and what we have asked for.
    theirs: Vec<u8>,
    ours: Vec<u8>,
    own_number: [u8; 32],
    /// From the last first message, which anybody could have sent.
    new: Option<([u8; 32], Keys)>,
    /// The access point has proved that it has them, too.
    proven: Option<([u8; 32], Keys)>,
    /// The highest one of a message that was genuine.
    counter: Option<u64>,
    /// The key for groups that is in use. Using it again would count its frames from the beginning.
    group: Option<(u8, [u8; 16])>,
}

impl Login {
    /// `theirs` and `ours` are the contents of the elements about protection. The number is random.
    pub fn new(
        secret: Secret,
        own: Address,
        access_point: Address,
        theirs: Vec<u8>,
        ours: Vec<u8>,
        own_number: [u8; 32],
    ) -> Self {
        Self {
            secret,
            own,
            access_point,
            theirs,
            ours,
            own_number,
            new: None,
            proven: None,
            counter: None,
            group: None,
        }
    }

    /// Whether the access point has answered at all.
    pub fn has_begun(&self) -> bool {
        self.new.is_some()
    }

    /// Takes a message. What is not genuine or makes no sense is ignored.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Reply, LoginError> {
        let Some(message) = Message::parse(bytes) else {
            return Ok(Reply::default());
        };
        if self.counter.is_some_and(|counter| message.counter <= counter) {
            return Ok(Reply::default());
        }
        let is_pair = message.flags & IS_PAIR != 0;
        let has_code = message.flags & HAS_CODE != 0;
        match (is_pair, has_code) {
            (true, false) => Ok(self.first(&message)),
            (true, true) => self.third(&message, bytes),
            (false, true) => self.group(&message, bytes),
            (false, false) => Ok(Reply::default()),
        }
    }

    /// The access point has sent its random number.
    fn first(&mut self, message: &Message) -> Reply {
        let keys = self.keys(&message.number);
        let element = ristux_wireless::frame::element(48, &self.ours);
        let answer = build(
            IS_PAIR | HAS_CODE,
            message.counter,
            &self.own_number,
            &element,
            &keys.check,
        );
        self.new = Some((message.number, keys));
        Reply {
            message: Some(answer),
            ..Reply::default()
        }
    }

    /// The access point proves that it knows the password, and sends the key for groups.
    fn third(&mut self, message: &Message, bytes: &[u8]) -> Result<Reply, LoginError> {
        let candidates = self.new.iter().chain(&self.proven);
        let mut fitting = candidates.filter(|(number, _)| *number == message.number);
        let Some((number, keys)) = fitting.next().cloned() else {
            return Ok(Reply::default());
        };
        let needed = INSTALL | IS_SECURE | IS_ENCRYPTED;
        if message.flags & needed != needed || !is_genuine(bytes, &keys.check) {
            return Ok(Reply::default());
        }
        let Some(data) = unwrap(&keys.read, message.data) else {
            return Ok(Reply::default());
        };
        self.counter = Some(message.counter);
        let mut elements = ristux_wireless::frame::elements(&data);
        if !elements.any(|(kind, contents)| kind == 48 && contents == self.theirs) {
            return Err(LoginError::Different);
        }
        let group = group_key(&data).ok_or(LoginError::NoGroupKey)?;

        let flags = IS_PAIR | HAS_CODE | IS_SECURE;
        let answer = build(flags, message.counter, &[0; 32], &[], &keys.check);
        let mut new = Vec::new();
        // The same message can come again if the answer was lost. The key is used only once,
        // because it would count its frames from the beginning again (KRACK).
        let is_known = self.proven.as_ref().is_some_and(|(known, _)| *known == number);
        if !is_known {
            new.push(Key {
                index: 0,
                is_group: false,
                bytes: keys.frames,
            });
        }
        self.proven = Some((number, keys));
        self.new = None;
        new.extend(self.use_group(group));
        Ok(Reply {
            message: Some(answer),
            keys: new,
            is_done: true,
        })
    }

    /// A new key for groups, which comes now and then.
    fn group(&mut self, message: &Message, bytes: &[u8]) -> Result<Reply, LoginError> {
        let Some((_, keys)) = &self.proven else {
            return Ok(Reply::default());
        };
        let needed = IS_SECURE | IS_ENCRYPTED;
        if message.flags & needed != needed || !is_genuine(bytes, &keys.check) {
            return Ok(Reply::default());
        }
        let Some(data) = unwrap(&keys.read, message.data) else {
            return Ok(Reply::default());
        };
        let check = keys.check;
        self.counter = Some(message.counter);
        let group = group_key(&data).ok_or(LoginError::NoGroupKey)?;
        let flags = HAS_CODE | IS_SECURE;
        Ok(Reply {
            message: Some(build(flags, message.counter, &[0; 32], &[], &check)),
            keys: self.use_group(group).into_iter().collect(),
            is_done: false,
        })
    }

    fn use_group(&mut self, (index, bytes): (u8, [u8; 16])) -> Option<Key> {
        if self.group == Some((index, bytes)) {
            return None;
        }
        self.group = Some((index, bytes));
        Some(Key {
            index,
            is_group: true,
            bytes,
        })
    }

    /// Makes the keys from the password, both addresses, and both random numbers.
    fn keys(&self, their_number: &[u8; 32]) -> Keys {
        const PURPOSE: &[u8] = b"Pairwise key expansion";
        let addresses = [self.own, self.access_point];
        let numbers = [&self.own_number, their_number];
        let mut input = Vec::new();
        input.extend(addresses.iter().min().into_iter().flatten());
        input.extend(addresses.iter().max().into_iter().flatten());
        input.extend(numbers.iter().min().into_iter().flat_map(|it| it.iter()));
        input.extend(numbers.iter().max().into_iter().flat_map(|it| it.iter()));
        let mut output = Vec::new();
        for turn in 0..3 {
            output.extend(code(&self.secret.0, &[PURPOSE, &[0], &input, &[turn]]));
        }
        let part = |start: usize| {
            let mut key = [0; 16];
            key.copy_from_slice(&output[start..start + 16]);
            key
        };
        Keys {
            check: part(0),
            read: part(16),
            frames: part(32),
        }
    }
}

impl<'a> Message<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        const FOR_KEYS: u8 = 2;
        let header = bytes.get(..LEAST)?;
        let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let data_len = usize::from(u16::from_be_bytes([header[97], header[98]]));
        let flags = u16::from_be_bytes([header[5], header[6]]);
        let is_known = header[1] == KEY_MESSAGE
            && header[4] == FOR_KEYS
            && flags & VERSION == AES_VERSION
            && flags & WANTS_ANSWER != 0
            && len + HEADER >= LEAST + data_len;
        if !is_known {
            return None;
        }
        Some(Self {
            flags,
            counter: u64::from_be_bytes(header[9..17].try_into().ok()?),
            number: header[17..49].try_into().ok()?,
            data: bytes.get(LEAST..LEAST + data_len)?,
        })
    }
}

fn code(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("keys have any length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// The message as it counts for its code, which is zero then.
fn code_of(message: &[u8], key: &[u8; 16]) -> [u8; 20] {
    code(key, &[&message[..CODE.start], &[0; 16], &message[CODE.end..]])
}

fn is_genuine(bytes: &[u8], key: &[u8; 16]) -> bool {
    // What the cable of an access point adds at the end does not count.
    let len = usize::from(u16::from_be_bytes([bytes[2], bytes[3]])) + HEADER;
    let Some(message) = bytes.get(..len).filter(|message| message.len() >= LEAST) else {
        return false;
    };
    let right = code_of(message, key);
    // Takes the same time wherever it differs.
    let differences = right.iter().zip(&message[CODE]).map(|(a, b)| a ^ b);
    differences.fold(0, |all, it| all | it) == 0
}

fn build(flags: u16, counter: u64, number: &[u8; 32], data: &[u8], key: &[u8; 16]) -> Vec<u8> {
    let mut message = vec![0; LEAST];
    let len = (LEAST - HEADER + data.len()) as u16;
    message[0] = 1;
    message[1] = KEY_MESSAGE;
    message[2..4].copy_from_slice(&len.to_be_bytes());
    message[4] = NEW_FORMAT;
    message[5..7].copy_from_slice(&(flags | AES_VERSION).to_be_bytes());
    message[9..17].copy_from_slice(&counter.to_be_bytes());
    message[17..49].copy_from_slice(number);
    message[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
    message.extend(data);
    let code = code_of(&message, key);
    message[CODE].copy_from_slice(&code[..16]);
    message
}

/// Decrypts keys (RFC 3394). None if they were changed.
fn unwrap(key: &[u8; 16], data: &[u8]) -> Option<Vec<u8>> {
    const PART: usize = 8;
    const START: [u8; PART] = [0xa6; PART];
    if data.len() < 3 * PART || !data.len().is_multiple_of(PART) {
        return None;
    }
    let cipher = Aes128::new(&Array::from(*key));
    let (first, rest) = data.split_at(PART);
    let mut check: [u8; PART] = first.try_into().ok()?;
    let mut parts = rest.to_vec();
    let count = parts.len() / PART;
    for turn in (0..6).rev() {
        for index in (0..count).rev() {
            let number = (count * turn + index + 1) as u64;
            let mut block = [0; 16];
            block[..PART].copy_from_slice(&(u64::from_be_bytes(check) ^ number).to_be_bytes());
            block[PART..].copy_from_slice(&parts[index * PART..][..PART]);
            let mut block = Array::from(block);
            cipher.decrypt_block(&mut block);
            check.copy_from_slice(&block[..PART]);
            parts[index * PART..][..PART].copy_from_slice(&block[PART..]);
        }
    }
    (check == START).then_some(parts)
}

/// Finds the key for groups among the elements, with its number.
fn group_key(data: &[u8]) -> Option<(u8, [u8; 16])> {
    const OF_MAKER: u8 = 221;
    const GROUP_KEY: [u8; 4] = [0x00, 0x0f, 0xac, 1];
    ristux_wireless::frame::elements(data).find_map(|(kind, contents)| {
        let key = contents.strip_prefix(&GROUP_KEY).filter(|_| kind == OF_MAKER)?;
        let (about, key) = key.split_first_chunk::<2>()?;
        let index = about[0] & 3;
        Some((index, key.try_into().ok()?)).filter(|_| index != 0)
    })
}

/// The other side, for the tests.
#[cfg(test)]
pub(crate) mod access_point {
    use aes::cipher::BlockCipherEncrypt;

    use super::*;

    pub struct AccessPoint {
        login: Login,
        pub number: [u8; 32],
        pub counter: u64,
        pub element: Vec<u8>,
        pub group: (u8, [u8; 16]),
        keys: Option<Keys>,
    }

    pub fn wrap(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
        let cipher = Aes128::new(&Array::from(*key));
        let mut check = [0xa6; 8];
        let mut parts = data.to_vec();
        let count = parts.len() / 8;
        for turn in 0..6 {
            for index in 0..count {
                let mut block = Array::from([0; 16]);
                block[..8].copy_from_slice(&check);
                block[8..].copy_from_slice(&parts[index * 8..][..8]);
                cipher.encrypt_block(&mut block);
                let number = (count * turn + index + 1) as u64;
                let first = u64::from_be_bytes(block[..8].try_into().unwrap());
                check = (first ^ number).to_be_bytes();
                parts[index * 8..][..8].copy_from_slice(&block[8..]);
            }
        }
        [&check[..], &parts].concat()
    }

    impl AccessPoint {
        pub fn new(secret: Secret, address: Address, station: Address, element: Vec<u8>) -> Self {
            let number = [0x77; 32];
            let login = Login::new(secret, address, station, vec![], vec![], number);
            Self {
                login,
                number,
                counter: 1,
                element,
                group: (1, [0x99; 16]),
                keys: None,
            }
        }

        fn message(&mut self, flags: u16, data: &[u8], check: &[u8; 16]) -> Vec<u8> {
            self.counter += 1;
            let mut message =
                build(flags | WANTS_ANSWER, self.counter, &self.number, data, check);
            if flags & HAS_CODE == 0 {
                message[CODE].fill(0);
            }
            message
        }

        pub fn first(&mut self) -> Vec<u8> {
            self.message(IS_PAIR, &[], &[0; 16])
        }

        /// Checks the second message. False if the password is wrong.
        pub fn second(&mut self, message: &[u8]) -> bool {
            let number: [u8; 32] = message[17..49].try_into().unwrap();
            let keys = self.login.keys(&number);
            let is_right = is_genuine(message, &keys.check);
            self.keys = Some(keys);
            is_right
        }

        fn group_data(&self) -> Vec<u8> {
            let (index, key) = self.group;
            [&[0xdd, 22, 0, 0x0f, 0xac, 1, index, 0][..], &key].concat()
        }

        pub fn third(&mut self) -> Vec<u8> {
            let keys = self.keys.clone().unwrap();
            let element = ristux_wireless::frame::element(48, &self.element);
            let mut data = [element, self.group_data()].concat();
            if !data.len().is_multiple_of(8) {
                data.push(0xdd);
                data.resize(data.len().next_multiple_of(8), 0);
            }
            let flags = IS_PAIR | INSTALL | HAS_CODE | IS_SECURE | IS_ENCRYPTED;
            self.message(flags, &wrap(&keys.read, &data), &keys.check)
        }

        pub fn new_group(&mut self) -> Vec<u8> {
            let keys = self.keys.clone().unwrap();
            let data = wrap(&keys.read, &self.group_data());
            self.message(HAS_CODE | IS_SECURE | IS_ENCRYPTED, &data, &keys.check)
        }

        pub fn is_answer(&self, message: &[u8]) -> bool {
            is_genuine(message, &self.keys.as_ref().unwrap().check)
        }

        pub fn frame_key(&self) -> [u8; 16] {
            self.keys.as_ref().unwrap().frames
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{access_point::AccessPoint, *};

    const OWN: Address = [2, 1, 1, 1, 1, 1];
    const POINT: Address = [2, 9, 9, 9, 9, 9];
    const ELEMENT: [u8; 4] = [1, 0, 0, 0x0f];

    fn both(password: &str) -> (Login, AccessPoint) {
        let secret = Secret::new("a good password", b"home").unwrap();
        let theirs = AccessPoint::new(secret, POINT, OWN, ELEMENT.to_vec());
        let secret = Secret::new(password, b"home").unwrap();
        let ours = Login::new(secret, OWN, POINT, ELEMENT.to_vec(), vec![1, 0], [0x33; 32]);
        (ours, theirs)
    }

    /// The examples of the standard (IEEE 802.11, J.4.2).
    #[test]
    fn passwords_become_keys() {
        for (password, name, key) in [
            (
                "password",
                "IEEE",
                "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e",
            ),
            (
                "ThisIsAPassword",
                "ThisIsASSID",
                "0dc0d6eb90555ed6419756b9a15ec3e3209b63df707dd508d14581f8982721af",
            ),
        ] {
            let secret = Secret::new(password, name.as_bytes()).unwrap();
            assert_eq!(secret.to_hex(), key);
            assert_eq!(Secret::new(key, b"other"), Some(secret));
        }
        for wrong in ["short", "with\nline", &"x".repeat(65), &"g".repeat(64), "ñandú123"] {
            assert_eq!(Secret::new(wrong, b"home"), None);
        }
    }

    /// The example of RFC 3394, 4.1.
    #[test]
    fn keys_are_unwrapped() {
        let bytes = |text: &str| -> Vec<u8> {
            let pairs = text.as_bytes().chunks(2);
            pairs
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect()
        };
        let key: [u8; 16] = bytes("000102030405060708090a0b0c0d0e0f").try_into().unwrap();
        let mut data = bytes("1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5");
        let expected = bytes("00112233445566778899aabbccddeeff");
        assert_eq!(unwrap(&key, &data), Some(expected));
        data[20] ^= 1;
        assert_eq!(unwrap(&key, &data), None);
        assert_eq!(unwrap(&key, &data[..8]), None);
    }

    #[test]
    fn both_sides_get_the_same_keys() {
        let (mut ours, mut theirs) = both("a good password");
        let second = ours.receive(&theirs.first()).unwrap();
        assert!(!second.is_done && second.keys.is_empty());
        assert!(theirs.second(&second.message.unwrap()));

        let third = theirs.third();
        let fourth = ours.receive(&third).unwrap();
        assert!(fourth.is_done && theirs.is_answer(&fourth.message.unwrap()));
        let [frames, group] = &fourth.keys[..] else {
            panic!("two keys");
        };
        assert_eq!((frames.is_group, frames.bytes), (false, theirs.frame_key()));
        assert_eq!((group.index, group.is_group, group.bytes), (1, true, [0x99; 16]));

        // Somebody sends the same message again, which changes nothing.
        assert_eq!(ours.receive(&third).unwrap(), Reply::default());
        // The access point has not got the answer. It gets one, but no key is used again.
        let again = ours.receive(&theirs.third()).unwrap();
        assert!(again.message.is_some() && again.keys.is_empty());

        theirs.group = (2, [0x44; 16]);
        let new = ours.receive(&theirs.new_group()).unwrap();
        assert!(theirs.is_answer(&new.message.unwrap()));
        assert_eq!((new.keys.len(), new.keys[0].index), (1, 2));
    }

    #[test]
    fn a_wrong_password_ends_after_the_second_message() {
        let (mut ours, mut theirs) = both("another password");
        let second = ours.receive(&theirs.first()).unwrap();
        assert!(!theirs.second(&second.message.unwrap()));
        // Also an access point that does not know it cannot go on.
        assert_eq!(ours.receive(&theirs.third()).unwrap(), Reply::default());
    }

    #[test]
    fn changed_messages_are_ignored() {
        let (mut ours, mut theirs) = both("a good password");
        let second = ours.receive(&theirs.first()).unwrap();
        assert!(theirs.second(&second.message.unwrap()));
        let third = theirs.third();
        for at in [6, 12, 30, 85, 110] {
            let mut changed = third.clone();
            changed[at] ^= 1;
            assert_eq!(ours.receive(&changed).unwrap(), Reply::default(), "{at}");
        }
        for len in 0..third.len() {
            assert_eq!(ours.receive(&third[..len]).unwrap(), Reply::default());
        }
        assert!(ours.receive(&third).unwrap().is_done);
    }

    #[test]
    fn another_protection_than_announced_is_an_error() {
        let (mut ours, mut theirs) = both("a good password");
        theirs.element = vec![9; 4];
        let second = ours.receive(&theirs.first()).unwrap();
        assert!(theirs.second(&second.message.unwrap()));
        assert_eq!(ours.receive(&theirs.third()), Err(LoginError::Different));
    }
}
