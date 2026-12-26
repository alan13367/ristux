use std::{cell::RefCell, io};

use super::*;

/// A disk in memory.
struct Memory(RefCell<Vec<u8>>);

impl Storage for Memory {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let data = self.0.borrow();
        let start = offset as usize;
        let part = data.get(start..start + buffer.len());
        buffer.copy_from_slice(part.ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }

    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        let start = offset as usize;
        self.0.borrow_mut()[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

const SIZE: usize = 18 << 20;

fn new_disk() -> (Memory, Header, Volume) {
    let disk = Memory(RefCell::new(vec![0xaa; SIZE]));
    let quick = Derivation::quick().unwrap();
    let (header, volume) = Header::create(&disk, SIZE as u64, "Test", b"first", quick).unwrap();
    (disk, header, volume)
}

#[test]
fn passphrases_open_the_same_data() {
    let (disk, mut header, volume) = new_disk();
    let quick = || Derivation::quick().unwrap();
    assert_eq!(
        header.add(&disk, &volume.key, b"second", quick()).unwrap(),
        1
    );
    let header = Header::read(&disk).unwrap();
    assert_eq!((header.label.as_str(), header.uuid.len()), ("Test", 36));
    for (number, passphrase) in [(0, "first"), (1, "second")] {
        let (slot, found) = header.unlock(&disk, passphrase.as_bytes()).unwrap();
        assert_eq!((slot, &*found.key), (number, &*volume.key));
        assert_eq!(
            (found.start, found.size, found.unit),
            (DATA_START, None, 512)
        );
    }
    let wrong = header.unlock(&disk, b"third").err().unwrap();
    assert!(matches!(wrong, Error::WrongPassphrase));
}

#[test]
fn removed_passphrases_are_gone() {
    let (disk, mut header, volume) = new_disk();
    let before = disk.0.borrow().clone();
    let last = header.remove(&disk, 0, false).unwrap_err();
    assert!(matches!(last, Error::LastSlot));
    header
        .add(&disk, &volume.key, b"second", Derivation::quick().unwrap())
        .unwrap();
    header.remove(&disk, 0, false).unwrap();
    assert!(matches!(
        header.remove(&disk, 0, false).unwrap_err(),
        Error::NoSuchSlot
    ));
    let header = Header::read(&disk).unwrap();
    assert!(header.unlock(&disk, b"first").is_err());
    assert_eq!(header.unlock(&disk, b"second").unwrap().0, 1);
    // Also when somebody has kept the old header.
    disk.write_at(&before[..FIRST_AREA as usize], 0).unwrap();
    let old = Header::read(&disk).unwrap();
    assert!(matches!(
        old.unlock(&disk, b"first").err().unwrap(),
        Error::WrongPassphrase
    ));
}

#[test]
fn one_damaged_header_is_enough() {
    for place in [0, HEADER as u64] {
        let (disk, _, volume) = new_disk();
        disk.write_at(&[0; 5000], place).unwrap();
        let header = Header::read(&disk).unwrap();
        assert_eq!(
            &*header.unlock(&disk, b"first").unwrap().1.key,
            &*volume.key
        );
    }
    let (disk, ..) = new_disk();
    disk.write_at(&[1], 5000).unwrap();
    disk.write_at(&[1], HEADER as u64 + 5000).unwrap();
    assert!(matches!(
        Header::read(&disk).unwrap_err(),
        Error::Damaged(_)
    ));
}

#[test]
fn the_number_of_passphrases_has_a_limit() {
    let (disk, mut header, volume) = new_disk();
    let mut add = || header.add(&disk, &volume.key, b"x", Derivation::quick().unwrap());
    let count = (1..100).take_while(|_| add().is_ok()).count();
    assert!((20..MOST_SLOTS).contains(&count), "{count}");
    let header = Header::read(&disk).unwrap();
    assert_eq!(header.slots().unwrap().len(), count + 1);
    assert!(header.unlock(&disk, b"first").is_ok());
}

#[test]
fn other_disks_are_not_opened() {
    let empty = Memory(RefCell::new(vec![0; SIZE]));
    assert!(matches!(Header::read(&empty).unwrap_err(), Error::NotLuks));
    let short = Memory(RefCell::new(vec![0; 100]));
    assert!(matches!(Header::read(&short).unwrap_err(), Error::NotLuks));
    let mut old = b"LUKS\xba\xbe\0\x01".to_vec();
    old.resize(SIZE, 0);
    let old = Memory(RefCell::new(old));
    assert!(Header::is_there(&old));
    assert!(matches!(
        Header::read(&old).unwrap_err(),
        Error::Unsupported(_)
    ));
    let quick = Derivation::quick().unwrap();
    let small = Header::create(&empty, DATA_START, "", b"x", quick);
    assert!(matches!(small.err().unwrap(), Error::TooSmall));
}

#[test]
fn keys_are_derived_as_elsewhere() {
    // The examples of RFC 9106 need a secret, so this one comes from the program `argon2`.
    let argon = Derivation::Argon2 {
        kind: String::from("argon2id"),
        rounds: 2,
        memory: 65536,
        lanes: 1,
        salt: b"somesalt".to_vec(),
    };
    let key = argon.apply(b"password", 32).unwrap();
    let digits: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        digits,
        "09316115d5cf24ed5a15a31a3ba326e5cf32edc24702987c02b6566f61913cf7"
    );
    // The tenth example of IEEE 1619 has sector 255.
    let key: Vec<u8> = [
        "2718281828459045235360287471352662497757247093699959574966967627",
        "3141592653589793238462643383279502884197169399375105820974944592",
    ]
    .concat()
    .as_bytes()
    .chunks(2)
    .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
    .collect();
    let plain: Vec<u8> = (0..256 * 512).map(|index| index as u8).collect();
    let mut data = plain.clone();
    crypto::xts(&key, &mut data, true).unwrap();
    assert_eq!(
        data[255 * 512..][..8],
        [0x1c, 0x3b, 0x3a, 0x10, 0x2f, 0x77, 0x03, 0x86]
    );
    assert_eq!(data[data.len() - 4..], [0xe1, 0x48, 0xc1, 0x51]);
    crypto::xts(&key, &mut data, false).unwrap();
    assert_eq!(data, plain);
    for len in 0..5 {
        let bytes = &plain[..len];
        assert_eq!(base64::decode(&base64::encode(bytes)).unwrap(), bytes);
    }
    assert_eq!(base64::encode(b"light wo"), "bGlnaHQgd28=");
}
