//! The headers of encrypted disks, in the format LUKS2 of Linux, so that `cryptsetup` there can open
//! what Ristux has made, and the other way round.
//!
//! The data is encrypted with a random key. The header keeps it several times, once for each
//! passphrase, encrypted with a key that takes long to calculate from the passphrase. The kernel
//! only gets the key of the data.
//!
//! The format: <https://gitlab.com/cryptsetup/LUKS2-docs>

mod base64;
mod crypto;
mod device;
pub mod terminal;

use std::{
    fmt, io,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

pub use crypto::Secret;
pub use device::{Mapping, close, mappings, open};

/// Where a header can be read and written, which is a device or a file.
pub trait Storage {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()>;
    /// Returns when everything is safe.
    fn sync(&self) -> io::Result<()>;
}

impl Storage for std::fs::File {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buffer, offset)
    }

    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(self, data, offset)
    }

    fn sync(&self) -> io::Result<()> {
        self.sync_all()
    }
}

/// The first part of each header, before the text.
const BINARY: usize = 4096;
/// Both together in the headers that are made here.
const HEADER: usize = 16 * 1024;
/// Where the second header can be, which depends on the size of the first one.
const SIZES: [u64; 9] = [
    0x4000, 0x8000, 0x1_0000, 0x2_0000, 0x4_0000, 0x8_0000, 0x10_0000, 0x20_0000, 0x40_0000,
];
const LARGEST_HEADER: u64 = 0x40_0000;
/// Where the data starts, as `cryptsetup` does it.
pub const DATA_START: u64 = 16 << 20;
const FIRST_AREA: u64 = 2 * HEADER as u64;
const AREA: u64 = 258_048;
const STRIPES: usize = 4000;
const KEY: usize = 64;
const MOST_SLOTS: usize = 32;
/// How long a guess should take.
pub const EFFORT: Duration = Duration::from_millis(2000);
/// In KiB. Less than this would help those who guess.
const LEAST_MEMORY: u32 = 64 * 1024;
const MOST_MEMORY: u32 = 1024 * 1024;
const LEAST_ROUNDS: u32 = 4;
const LANES: u32 = 4;

#[derive(Debug)]
pub enum Error {
    /// There is no header here.
    NotLuks,
    /// It was made by something newer, or for something that Ristux does not have.
    Unsupported(String),
    Damaged(String),
    WrongPassphrase,
    NoFreeSlot,
    NoSuchSlot,
    /// Nobody could open the disk any more.
    LastSlot,
    TooSmall,
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLuks => f.write_str("this is not an encrypted disk (LUKS)"),
            Self::Unsupported(what) => write!(f, "{what} is not supported"),
            Self::Damaged(what) => write!(f, "the header is damaged: {what}"),
            Self::WrongPassphrase => f.write_str("no key fits this passphrase"),
            Self::NoFreeSlot => f.write_str("there is no room for another passphrase"),
            Self::NoSuchSlot => f.write_str("there is no such passphrase"),
            Self::LastSlot => f.write_str("this is the last passphrase"),
            Self::TooSmall => f.write_str("the disk is too small"),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

type Result<T> = std::result::Result<T, Error>;

fn damaged(what: &str) -> Error {
    Error::Damaged(String::from(what))
}

/// How a key is calculated from a passphrase.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Derivation {
    Argon2 {
        /// `argon2id`, or the older `argon2i`.
        kind: String,
        rounds: u32,
        /// In KiB.
        memory: u32,
        lanes: u32,
        salt: Vec<u8>,
    },
    Pbkdf2 {
        hash: String,
        iterations: u32,
        salt: Vec<u8>,
    },
}

impl Derivation {
    /// For a new passphrase: as much memory as is sensible, and then as many rounds as fit into the
    /// time.
    pub fn measured(effort: Duration) -> Result<Self> {
        // The next start has to have as much, and other programs need some now.
        let most = (total_memory() / 1024 / 4).min(free_memory() / 1024 / 2);
        let most = most.clamp(u64::from(LEAST_MEMORY), u64::from(MOST_MEMORY));
        let (mut memory, mut rounds) = (LEAST_MEMORY, LEAST_ROUNDS);
        let with = |memory, rounds, salt| Self::Argon2 {
            kind: String::from("argon2id"),
            rounds,
            memory,
            lanes: LANES,
            salt,
        };
        let start = Instant::now();
        with(memory, rounds, vec![0; 32]).apply(b"measured", KEY)?;
        let took = start.elapsed().max(Duration::from_millis(1));
        let factor = effort.as_secs_f64() / took.as_secs_f64();
        if factor > 1.0 {
            let wanted = (f64::from(memory) * factor).min(most as f64);
            let left = f64::from(memory) * factor / wanted;
            memory = wanted as u32 / LANES / 4 * LANES * 4;
            rounds = (f64::from(rounds) * left) as u32;
        }
        Ok(with(memory, rounds.max(LEAST_ROUNDS), crypto::random(32)?))
    }

    /// Without effort, for tests and for keys that are random already.
    pub fn quick() -> Result<Self> {
        Ok(Self::Argon2 {
            kind: String::from("argon2id"),
            rounds: LEAST_ROUNDS,
            memory: 32,
            lanes: LANES,
            salt: crypto::random(32)?,
        })
    }

    fn apply(&self, passphrase: &[u8], len: usize) -> Result<Secret> {
        let mut key = Secret::zeroed(len);
        match self {
            Self::Argon2 {
                kind,
                rounds,
                memory,
                lanes,
                salt,
            } => crypto::argon2(kind, [*memory, *rounds, *lanes], salt, passphrase, &mut key)?,
            Self::Pbkdf2 {
                hash,
                iterations,
                salt,
            } => crypto::pbkdf2(hash, *iterations, salt, passphrase, &mut key)?,
        }
        Ok(key)
    }

    fn parse(value: &Value) -> Result<Self> {
        let kind = text(value, "type")?;
        let salt = bytes(value, "salt")?;
        match kind {
            "argon2id" | "argon2i" => Ok(Self::Argon2 {
                kind: String::from(kind),
                rounds: small(value, "time")?,
                memory: small(value, "memory")?,
                lanes: small(value, "cpus")?,
                salt,
            }),
            "pbkdf2" => Ok(Self::Pbkdf2 {
                hash: String::from(text(value, "hash")?),
                iterations: small(value, "iterations")?,
                salt,
            }),
            _ => Err(Error::Unsupported(format!("the key derivation {kind}"))),
        }
    }

    fn value(&self) -> Value {
        match self {
            Self::Argon2 {
                kind,
                rounds,
                memory,
                lanes,
                salt,
            } => json!({
                "type": kind, "time": rounds, "memory": memory, "cpus": lanes,
                "salt": base64::encode(salt),
            }),
            Self::Pbkdf2 {
                hash,
                iterations,
                salt,
            } => json!({
                "type": "pbkdf2", "hash": hash, "iterations": iterations,
                "salt": base64::encode(salt),
            }),
        }
    }
}

/// In bytes, or a guess if nobody says it.
fn total_memory() -> u64 {
    // SAFETY: these have no requirements.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    match (u64::try_from(pages), u64::try_from(size)) {
        (Ok(pages), Ok(size)) if pages > 0 => pages.saturating_mul(size),
        _ => 1 << 30,
    }
}

/// What programs could still get, in bytes, if the system says it.
fn free_memory() -> u64 {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"));
    let number = line.and_then(|line| line.trim().strip_suffix(" kB")?.trim().parse::<u64>().ok());
    number.map_or(u64::MAX, |number| number.saturating_mul(1024))
}

fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name].as_str().ok_or_else(|| damaged(name))
}

/// Large numbers are texts, because not all programs can read them otherwise.
fn large(value: &Value, name: &str) -> Result<u64> {
    text(value, name)?.parse().map_err(|_| damaged(name))
}

fn small(value: &Value, name: &str) -> Result<u32> {
    let number = value[name].as_u64();
    number
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| damaged(name))
}

fn bytes(value: &Value, name: &str) -> Result<Vec<u8>> {
    base64::decode(text(value, name)?).ok_or_else(|| damaged(name))
}

fn object<'a>(value: &'a Value, name: &str) -> Result<&'a Map<String, Value>> {
    value[name].as_object().ok_or_else(|| damaged(name))
}

/// Where the data is, and its key: what the kernel has to know.
pub struct Volume {
    pub key: Secret,
    /// In bytes from the start of the device.
    pub start: u64,
    /// In bytes, or everything that follows.
    pub size: Option<u64>,
    /// How many bytes are encrypted together.
    pub unit: u32,
}

/// Where a passphrase was found, for messages.
pub struct Slot {
    pub number: usize,
    pub derivation: Derivation,
}

#[derive(Clone, Debug)]
pub struct Header {
    size: u64,
    sequence: u64,
    pub label: String,
    pub uuid: String,
    subsystem: [u8; 48],
    content: Value,
}

fn trimmed(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|byte| *byte == 0);
    String::from_utf8_lossy(&bytes[..end.unwrap_or(bytes.len())]).into_owned()
}

impl Header {
    /// Whether a device begins like an encrypted one, of any version.
    pub fn is_there(storage: &impl Storage) -> bool {
        let mut start = [0; 6];
        storage.read_at(&mut start, 0).is_ok() && start == *b"LUKS\xba\xbe"
    }

    /// Reads the header with the last change. If one of the two is damaged, the other one counts.
    pub fn read(storage: &impl Storage) -> Result<Self> {
        let first = Self::read_one(storage, 0);
        let places: Vec<u64> = match &first {
            Ok(header) => vec![header.size],
            Err(Error::Unsupported(_)) => return first,
            Err(_) => SIZES.to_vec(),
        };
        let second = places
            .iter()
            .find_map(|place| Self::read_one(storage, *place).ok());
        match (first, second) {
            (Ok(first), Some(second)) if second.sequence > first.sequence => Ok(second),
            (Ok(first), _) => Ok(first),
            (Err(_), Some(second)) => Ok(second),
            (Err(err), None) => Err(err),
        }
    }

    fn read_one(storage: &impl Storage, place: u64) -> Result<Self> {
        let mut binary = [0; BINARY];
        storage
            .read_at(&mut binary, place)
            .map_err(|err| match err {
                err if err.kind() == io::ErrorKind::UnexpectedEof => Error::NotLuks,
                err => Error::Io(err),
            })?;
        let magic: &[u8; 6] = if place == 0 {
            b"LUKS\xba\xbe"
        } else {
            b"SKUL\xba\xbe"
        };
        if binary[..6] != *magic {
            return Err(Error::NotLuks);
        }
        let number =
            |place: usize| u64::from_be_bytes(std::array::from_fn(|index| binary[place + index]));
        match u16::from_be_bytes([binary[6], binary[7]]) {
            2 => {}
            1 => return Err(Error::Unsupported(String::from("the old format LUKS1"))),
            version => return Err(Error::Unsupported(format!("version {version} of LUKS"))),
        }
        let size = number(8);
        if !SIZES.contains(&size) || size > LARGEST_HEADER || number(256) != place {
            return Err(damaged("its size"));
        }
        if trimmed(&binary[72..104]) != "sha256" {
            return Err(Error::Unsupported(String::from("the checksum")));
        }
        let mut all = vec![0; size as usize];
        storage.read_at(&mut all, place)?;
        let sum: [u8; 32] = std::array::from_fn(|index| all[448 + index]);
        all[448..512].fill(0);
        if crypto::sha256(&all) != sum {
            return Err(damaged("the checksum"));
        }
        let content = serde_json::from_str(&trimmed(&all[BINARY..]));
        Ok(Self {
            size,
            sequence: number(16),
            label: trimmed(&binary[24..72]),
            uuid: trimmed(&binary[168..208]),
            subsystem: std::array::from_fn(|index| binary[208 + index]),
            content: content.map_err(|_| damaged("its text"))?,
        })
    }

    /// Writes one copy after the other, so that a power cut leaves one of them.
    fn write(&mut self, storage: &impl Storage) -> Result<()> {
        self.sequence += 1;
        let text = self.content.to_string();
        if BINARY + text.len() >= self.size as usize {
            return Err(Error::NoFreeSlot);
        }
        for (place, magic) in [(0, b"LUKS\xba\xbe"), (self.size, b"SKUL\xba\xbe")] {
            let mut all = vec![0; self.size as usize];
            let mut put = |place: usize, bytes: &[u8]| {
                all[place..place + bytes.len()].copy_from_slice(bytes);
            };
            put(0, magic);
            put(6, &2u16.to_be_bytes());
            put(8, &self.size.to_be_bytes());
            put(16, &self.sequence.to_be_bytes());
            put(24, self.label.as_bytes());
            put(72, b"sha256");
            put(104, &crypto::random(64)?);
            put(168, self.uuid.as_bytes());
            put(208, &self.subsystem);
            put(256, &place.to_be_bytes());
            put(BINARY, text.as_bytes());
            let sum = crypto::sha256(&all);
            all[448..480].copy_from_slice(&sum);
            storage.write_at(&all, place)?;
            storage.sync()?;
        }
        Ok(())
    }

    /// Makes a new encrypted disk with one passphrase. `bytes` is the size of the device.
    pub fn create(
        storage: &impl Storage,
        bytes: u64,
        label: &str,
        passphrase: &[u8],
        derivation: Derivation,
    ) -> Result<(Self, Volume)> {
        if bytes < DATA_START + (1 << 20) {
            return Err(Error::TooSmall);
        }
        let key = Secret::random(KEY)?;
        let salt = crypto::random(32)?;
        const ITERATIONS: u32 = 100_000;
        let mut digest = Secret::zeroed(32);
        crypto::pbkdf2("sha256", ITERATIONS, &salt, &key, &mut digest)?;
        let mut header = Self {
            size: HEADER as u64,
            sequence: 0,
            label: label.chars().filter(char::is_ascii).take(47).collect(),
            uuid: new_uuid()?,
            subsystem: [0; 48],
            content: json!({
                "keyslots": {},
                "tokens": {},
                "segments": {"0": {
                    "type": "crypt", "offset": DATA_START.to_string(), "size": "dynamic",
                    "iv_tweak": "0", "encryption": "aes-xts-plain64", "sector_size": 512,
                }},
                "digests": {"0": {
                    "type": "pbkdf2", "keyslots": [], "segments": ["0"], "hash": "sha256",
                    "iterations": ITERATIONS, "salt": base64::encode(&salt),
                    "digest": base64::encode(&digest),
                }},
                "config": {
                    "json_size": (HEADER - BINARY).to_string(),
                    "keyslots_size": (DATA_START - FIRST_AREA).to_string(),
                },
            }),
        };
        // Nothing of an older header may be found again.
        storage.write_at(&vec![0; FIRST_AREA as usize], 0)?;
        header.add(storage, &key, passphrase, derivation)?;
        let volume = header.volume(key)?;
        Ok((header, volume))
    }

    /// The numbers of the passphrases.
    pub fn slots(&self) -> Result<Vec<Slot>> {
        let slots = object(&self.content, "keyslots")?.iter();
        let mut slots: Vec<Slot> = slots
            .map(|(number, slot)| {
                Ok(Slot {
                    number: number.parse().map_err(|_| damaged("a number"))?,
                    derivation: Derivation::parse(&slot["kdf"])?,
                })
            })
            .collect::<Result<_>>()?;
        slots.sort_by_key(|slot| slot.number);
        Ok(slots)
    }

    /// Everything but the secrets, as `cryptsetup luksDump` shows it.
    pub fn description(&self) -> String {
        let or_none = |text: &str, none: &str| match text {
            "" => none.to_owned(),
            text => text.to_owned(),
        };
        let plain = |value: &Value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let mut text = format!(
            "LUKS header information\n\
             Version:       \t2\n\
             Epoch:         \t{}\n\
             Metadata area: \t{} [bytes]\n\
             Keyslots area: \t{} [bytes]\n\
             UUID:          \t{}\n\
             Label:         \t{}\n\
             Subsystem:     \t{}\n\
             Flags:       \t(no flags)\n\n\
             Data segments:\n",
            self.sequence,
            self.size,
            plain(&self.content["config"]["keyslots_size"]),
            self.uuid,
            or_none(&self.label, "(no label)"),
            or_none(&trimmed(&self.subsystem), "(no subsystem)"),
        );
        let entries = |name: &str| self.content[name].as_object().into_iter().flatten();
        for (number, segment) in entries("segments") {
            let length = match plain(&segment["size"]).as_str() {
                "dynamic" => String::from("(whole device)"),
                size => format!("{size} [bytes]"),
            };
            text += &format!(
                "  {number}: {}\n\toffset: {} [bytes]\n\tlength: {length}\n\
                 \tcipher: {}\n\tsector: {} [bytes]\n\n",
                plain(&segment["type"]),
                plain(&segment["offset"]),
                plain(&segment["encryption"]),
                plain(&segment["sector_size"]),
            );
        }
        text += "Keyslots:\n";
        for (number, slot) in entries("keyslots") {
            let bits = |value: &Value| value["key_size"].as_u64().unwrap_or(0) * 8;
            let (kdf, area) = (&slot["kdf"], &slot["area"]);
            text += &format!(
                "  {number}: {}\n\tKey:        {} bits\n\tPriority:   normal\n\
                 \tCipher:     {}\n\tCipher key: {} bits\n\tPBKDF:      {}\n",
                plain(&slot["type"]),
                bits(slot),
                plain(&area["encryption"]),
                bits(area),
                plain(&kdf["type"]),
            );
            for (title, name) in [
                ("Hash:      ", "hash"),
                ("Iterations:", "iterations"),
                ("Time cost: ", "time"),
                ("Memory:    ", "memory"),
                ("Threads:   ", "cpus"),
            ] {
                if !kdf[name].is_null() {
                    text += &format!("\t{title} {}\n", plain(&kdf[name]));
                }
            }
            text += &format!(
                "\tAF stripes: {}\n\tAF hash:    {}\n\
                 \tArea offset:{} [bytes]\n\tArea length:{} [bytes]\n\tDigest ID:  0\n",
                plain(&slot["af"]["stripes"]),
                plain(&slot["af"]["hash"]),
                plain(&area["offset"]),
                plain(&area["size"]),
            );
        }
        text += "Tokens:\nDigests:\n";
        for (number, digest) in entries("digests") {
            text += &format!(
                "  {number}: {}\n\tHash:       {}\n\tIterations: {}\n",
                plain(&digest["type"]),
                plain(&digest["hash"]),
                plain(&digest["iterations"]),
            );
        }
        text
    }

    /// Finds the key of the data with a passphrase. Returns the number of the slot, too.
    pub fn unlock(&self, storage: &impl Storage, passphrase: &[u8]) -> Result<(usize, Volume)> {
        let mut problem = None;
        for slot in self.slots()? {
            match self.unlock_slot(storage, slot.number, passphrase) {
                Ok(found) => return Ok(found),
                Err(Error::WrongPassphrase) => {}
                // Another one may still work.
                Err(err) => problem = Some(err),
            }
        }
        Err(problem.unwrap_or(Error::WrongPassphrase))
    }

    /// The same with only one of the slots.
    pub fn unlock_slot(
        &self,
        storage: &impl Storage,
        number: usize,
        passphrase: &[u8],
    ) -> Result<(usize, Volume)> {
        let slots = self.slots()?;
        let slot = slots.iter().find(|slot| slot.number == number);
        let slot = slot.ok_or(Error::NoSuchSlot)?;
        let key = self.key_in(storage, number, &slot.derivation, passphrase)?;
        Ok((number, self.volume(key)?))
    }

    fn key_in(
        &self,
        storage: &impl Storage,
        number: usize,
        derivation: &Derivation,
        passphrase: &[u8],
    ) -> Result<Secret> {
        let slot = &self.content["keyslots"][number.to_string()];
        let (af, area) = (&slot["af"], &slot["area"]);
        let key_len = small(slot, "key_size")? as usize;
        let stripes = small(af, "stripes")? as usize;
        let area_key = small(area, "key_size")? as usize;
        let (place, size) = (large(area, "offset")?, large(area, "size")?);
        let len = key_len
            .checked_mul(stripes)
            .ok_or_else(|| damaged("a slot"))?;
        let is_usual = text(area, "encryption")? == "aes-xts-plain64"
            && matches!(area_key, 32 | 64)
            && matches!(key_len, 32 | 64);
        if !is_usual {
            return Err(Error::Unsupported(String::from("the encryption of a slot")));
        }
        if len as u64 > size || size > DATA_START || place < 2 * self.size {
            return Err(damaged("a slot"));
        }
        let mut material = Secret::zeroed(len.next_multiple_of(512));
        storage.read_at(&mut material, place)?;
        let key = derivation.apply(passphrase, area_key)?;
        crypto::xts(&key, &mut material, false)?;
        let key = crypto::merge(&material[..len], key_len, text(af, "hash")?)?;
        match self.is_key(number, &key)? {
            true => Ok(key),
            false => Err(Error::WrongPassphrase),
        }
    }

    fn is_key(&self, slot: usize, key: &[u8]) -> Result<bool> {
        let slot = slot.to_string();
        for digest in object(&self.content, "digests")?.values() {
            let slots = digest["keyslots"]
                .as_array()
                .ok_or_else(|| damaged("a digest"))?;
            if !slots.iter().any(|other| *other == slot.as_str()) {
                continue;
            }
            let right = bytes(digest, "digest")?;
            let mut found = Secret::zeroed(right.len());
            let iterations = small(digest, "iterations")?;
            let salt = bytes(digest, "salt")?;
            crypto::pbkdf2(text(digest, "hash")?, iterations, &salt, key, &mut found)?;
            return Ok(!right.is_empty() && *found == *right);
        }
        Ok(false)
    }

    fn volume(&self, key: Secret) -> Result<Volume> {
        let segments = object(&self.content, "segments")?;
        let mut segments = segments.values();
        let (Some(segment), None) = (segments.next(), segments.next()) else {
            return Err(Error::Unsupported(String::from(
                "a disk that is being changed",
            )));
        };
        let encryption = text(segment, "encryption")?;
        if text(segment, "type")? != "crypt" || encryption != "aes-xts-plain64" || key.len() != KEY
        {
            let bits = key.len() * 8;
            return Err(Error::Unsupported(format!("{encryption} with {bits} bits")));
        }
        if large(segment, "iv_tweak")? != 0 {
            return Err(Error::Unsupported(String::from(
                "another start of the numbers",
            )));
        }
        let unit = small(segment, "sector_size")?;
        if !matches!(unit, 512 | 4096) {
            return Err(Error::Unsupported(format!("a sector size of {unit}")));
        }
        Ok(Volume {
            key,
            start: large(segment, "offset")?,
            size: match text(segment, "size")? {
                "dynamic" => None,
                _ => Some(large(segment, "size")?),
            },
            unit,
        })
    }

    /// Adds a passphrase for the key of the data. Returns its number.
    pub fn add(
        &mut self,
        storage: &impl Storage,
        key: &Secret,
        passphrase: &[u8],
        derivation: Derivation,
    ) -> Result<usize> {
        let slots = object(&self.content, "keyslots")?;
        let number = (0..MOST_SLOTS)
            .find(|number| !slots.contains_key(&number.to_string()))
            .ok_or(Error::NoFreeSlot)?;
        let place = self.free_area()?;
        let mut material = Secret::zeroed((KEY * STRIPES).next_multiple_of(512));
        crypto::split(key, &mut material[..KEY * STRIPES])?;
        let area_key = derivation.apply(passphrase, KEY)?;
        crypto::xts(&area_key, &mut material, true)?;
        storage.write_at(&material, place)?;
        storage.sync()?;
        let content = self.content.clone();
        self.content["keyslots"][number.to_string()] = json!({
            "type": "luks2", "key_size": KEY,
            "af": {"type": "luks1", "stripes": STRIPES, "hash": "sha256"},
            "area": {
                "type": "raw", "offset": place.to_string(), "size": AREA.to_string(),
                "encryption": "aes-xts-plain64", "key_size": KEY,
            },
            "kdf": derivation.value(),
        });
        if let Some(slots) = self.content["digests"]["0"]["keyslots"].as_array_mut() {
            slots.push(json!(number.to_string()));
        }
        self.write(storage)
            .inspect_err(|_| self.content = content)?;
        Ok(number)
    }

    /// A place for a slot that no other one uses.
    fn free_area(&self) -> Result<u64> {
        let start = 2 * self.size;
        let end = start + large(&self.content["config"], "keyslots_size")?;
        let used: Vec<(u64, u64)> = object(&self.content, "keyslots")?
            .values()
            .map(|slot| {
                Ok((
                    large(&slot["area"], "offset")?,
                    large(&slot["area"], "size")?,
                ))
            })
            .collect::<Result<_>>()?;
        let mut place = start;
        while place + AREA <= end {
            let is_free =
                |(other, size): &(u64, u64)| place + AREA <= *other || other + size <= place;
            if used.iter().all(is_free) {
                return Ok(place);
            }
            place += AREA;
        }
        Err(Error::NoFreeSlot)
    }

    /// Makes a passphrase useless. The last one only goes if `is_sure`.
    pub fn remove(&mut self, storage: &impl Storage, number: usize, is_sure: bool) -> Result<()> {
        let name = number.to_string();
        let slots = object(&self.content, "keyslots")?;
        let slot = slots.get(&name).ok_or(Error::NoSuchSlot)?;
        if slots.len() == 1 && !is_sure {
            return Err(Error::LastSlot);
        }
        let area = &slot["area"];
        let (place, size) = (large(area, "offset")?, large(area, "size")?);
        if place < 2 * self.size || size > DATA_START {
            return Err(damaged("a slot"));
        }
        // The key first, so that it is gone even if the rest fails.
        storage.write_at(&crypto::random(size as usize)?, place)?;
        storage.sync()?;
        if let Some(slots) = self.content["keyslots"].as_object_mut() {
            slots.remove(&name);
        }
        if let Some(digests) = self.content["digests"].as_object_mut() {
            for digest in digests.values_mut() {
                if let Some(slots) = digest["keyslots"].as_array_mut() {
                    slots.retain(|other| *other != name.as_str());
                }
            }
        }
        self.write(storage)
    }
}

fn new_uuid() -> io::Result<String> {
    let mut bytes = crypto::random(16)?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let parts = [0..8, 8..12, 12..16, 16..20, 20..32].map(|part| &digits[part]);
    Ok(parts.join("-"))
}

#[cfg(test)]
mod tests;
