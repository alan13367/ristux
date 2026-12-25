//! Packs the image of installation media, which the boot loader puts into memory as a whole. The
//! kernel unpacks the parts that it needs. `kernel/src/storage/packed.rs` has the format.
//!
//! Tests: `rustc --edition 2024 -O --test tools/pack_image.rs -o /tmp/pack_test && /tmp/pack_test`

use std::{
    env, fs,
    io::{self, BufWriter, Write},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

#[path = "../kernel/src/storage/packed.rs"]
mod packed;

use packed::{BLOCK, ENTRY, HEADER, LEAST_MATCH, Packed};

/// How many places with the same start are compared. More make the result hardly smaller.
const MOST_TRIES: usize = 128;
const HASH_BITS: u32 = 16;
/// The largest distance that the format has.
const WINDOW: usize = 65_535;
/// Rules of the format: a block ends with so many bytes that are not part of a match, and no match
/// starts later than this before the end.
const LAST_LITERALS: usize = 5;
const LAST_START: usize = 12;

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [input, output] = args.as_slice() else {
        eprintln!("usage: pack_image IMAGE OUTPUT");
        std::process::exit(2);
    };
    let image = fs::read(input)?;
    let packed = pack_image(&image);
    check(&image, &packed);
    let mut file = BufWriter::new(fs::File::create(output)?);
    file.write_all(&packed)?;
    file.flush()?;
    let megabytes = |bytes: usize| bytes / (1024 * 1024);
    let (before, after) = (megabytes(image.len()), megabytes(packed.len()));
    println!("Packed {before} MiB into {after} MiB.");
    Ok(())
}

fn pack_image(image: &[u8]) -> Vec<u8> {
    let count = image.len().div_ceil(BLOCK);
    let next = AtomicUsize::new(0);
    let done = Mutex::new(vec![Vec::new(); count]);
    let threads = thread::available_parallelism().map_or(1, usize::from);
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let number = next.fetch_add(1, Ordering::Relaxed);
                    let Some(block) = image.chunks(BLOCK).nth(number) else {
                        break;
                    };
                    let mut block = block.to_vec();
                    block.resize(BLOCK, 0);
                    let new = if block.iter().all(|byte| *byte == 0) {
                        Vec::new()
                    } else {
                        Some(pack(&block)).filter(|new| new.len() < BLOCK).unwrap_or(block)
                    };
                    done.lock().unwrap()[number] = new;
                }
            });
        }
    });
    let blocks = done.into_inner().unwrap();
    let mut entries = Vec::new();
    let mut place = (HEADER + count * ENTRY) as u64;
    for block in &blocks {
        entries.extend(packed::entry(place, block));
        place += block.len() as u64;
    }
    let mut all = packed::header(image.len() as u64, count, &entries).to_vec();
    all.extend(entries);
    all.extend(blocks.into_iter().flatten());
    all
}

/// Unpacks everything again, as the kernel does it.
fn check(image: &[u8], data: &[u8]) {
    let packed = Packed::new(data).expect("the header is wrong");
    let mut output = Box::new([0; BLOCK]);
    for (number, block) in image.chunks(BLOCK).enumerate() {
        packed.read(number, &mut output).expect("a block cannot be unpacked");
        assert!(output[..block.len()] == *block, "block {number} is different");
        assert!(output[block.len()..].iter().all(|byte| *byte == 0));
    }
    assert_eq!(packed.size, image.len() as u64);
}

/// Finds earlier places with the same four bytes.
struct Places {
    /// The last place for each hash, and for each place the one before it, both plus one.
    last: Vec<u32>,
    before: Vec<u32>,
    added: usize,
}

impl Places {
    fn hash(data: &[u8], at: usize) -> usize {
        let start = u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        (start.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
    }

    /// The longest match for a place: its length and distance.
    fn find(&mut self, data: &[u8], at: usize) -> (usize, usize) {
        while self.added < at {
            let last = &mut self.last[Self::hash(data, self.added)];
            self.before[self.added] = *last;
            self.added += 1;
            *last = self.added as u32;
        }
        let most = data.len() - LAST_LITERALS - at;
        let mut best = (0, 0);
        let mut place = self.last[Self::hash(data, at)] as usize;
        for _ in 0..MOST_TRIES {
            if place == 0 || at - (place - 1) > WINDOW {
                break;
            }
            let start = place - 1;
            place = self.before[start] as usize;
            // Only one that is longer can be better.
            if best.0 > 0 && data[start + best.0] != data[at + best.0] {
                continue;
            }
            let pairs = data[start..].iter().zip(&data[at..at + most]);
            let len = pairs.take_while(|(a, b)| a == b).count();
            if len > best.0 {
                best = (len, at - start);
                if len == most {
                    break;
                }
            }
        }
        best
    }
}

/// Packs a block with the format of LZ4.
fn pack(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len() / 2);
    let mut places = Places {
        last: vec![0; 1 << HASH_BITS],
        before: vec![0; data.len()],
        added: 0,
    };
    let (mut at, mut start) = (0, 0);
    while at + LAST_START < data.len() {
        let mut found = places.find(data, at);
        if found.0 < LEAST_MATCH {
            at += 1;
            continue;
        }
        // One that starts a byte later may be longer.
        while at + 1 + LAST_START < data.len() {
            let later = places.find(data, at + 1);
            if later.0 <= found.0 + 1 {
                break;
            }
            found = later;
            at += 1;
        }
        let (len, distance) = found;
        add(&mut output, &data[start..at], Some((len, distance)));
        at += len;
        start = at;
    }
    add(&mut output, &data[start..], None);
    output
}

fn add(output: &mut Vec<u8>, literals: &[u8], found: Option<(usize, usize)>) {
    let more = found.map_or(0, |(len, _)| len - LEAST_MATCH);
    output.push((literals.len().min(15) << 4 | more.min(15)) as u8);
    add_length(output, literals.len());
    output.extend(literals);
    if let Some((_, distance)) = found {
        output.extend((distance as u16).to_le_bytes());
        add_length(output, more);
    }
}

fn add_length(output: &mut Vec<u8>, length: usize) {
    if let Some(mut rest) = length.checked_sub(15) {
        while rest >= 255 {
            output.push(255);
            rest -= 255;
        }
        output.push(rest as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Always the same numbers, so that nothing depends on chance.
    fn random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn sample() -> Vec<u8> {
        let mut state = 1;
        let mut image = vec![0; BLOCK];
        image.extend((0..BLOCK).map(|_| random(&mut state) as u8));
        while image.len() < 6 * BLOCK + 777 {
            let byte = random(&mut state) as u8 % 7;
            let count = random(&mut state) as usize % 700;
            match byte {
                0 => image.extend(vec![byte; count * 40]),
                1..4 => {
                    let start = random(&mut state) as usize % (image.len() - 40_000);
                    image.extend_from_within(start..start + count);
                }
                _ => image.extend((0..count).map(|_| random(&mut state) as u8 % 9)),
            }
        }
        image
    }

    #[test]
    fn images_stay_the_same() {
        for image in [sample(), Vec::new(), vec![7], vec![0; 3 * BLOCK]] {
            check(&image, &pack_image(&image));
        }
        let packed = pack_image(&sample());
        assert!(packed.len() < 3 * BLOCK);
    }

    #[test]
    fn errors_are_noticed() {
        let packed = pack_image(&sample());
        let mut state = 2;
        let mut output = Box::new([0; BLOCK]);
        for _ in 0..300 {
            let mut broken = packed.clone();
            let at = random(&mut state) as usize % broken.len();
            broken[at] ^= 1 << (random(&mut state) % 8);
            // The last bytes of the header mean nothing.
            let is_noticed = match Packed::new(&broken) {
                Err(_) => true,
                Ok(image) => (0..image.count).any(|it| image.read(it, &mut output).is_err()),
            };
            assert!(is_noticed || (28..HEADER).contains(&at), "byte {at}");
        }
        for len in (0..packed.len()).step_by(997) {
            let is_whole = Packed::new(&packed[..len])
                .is_ok_and(|image| (0..image.count).all(|it| image.read(it, &mut output).is_ok()));
            assert!(!is_whole);
        }
    }

    /// Also with a checksum that fits, no input may do any harm.
    #[test]
    fn wrong_blocks_do_no_harm() {
        let mut state = 3;
        let mut output = Box::new([0; BLOCK]);
        let block = pack(&sample()[3 * BLOCK..4 * BLOCK]);
        for _ in 0..3000 {
            let mut block = block.clone();
            for _ in 0..=random(&mut state) % 4 {
                let at = random(&mut state) as usize % block.len().min(3000);
                block[at] = random(&mut state) as u8;
            }
            block.truncate(block.len() - random(&mut state) as usize % 3);
            let entry = packed::entry((HEADER + ENTRY) as u64, &block);
            let mut all = packed::header(BLOCK as u64, 1, &entry).to_vec();
            all.extend(entry);
            all.extend(block);
            let _ = Packed::new(&all).unwrap().read(0, &mut output);
        }
    }
}
