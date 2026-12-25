//! Which file of the system belongs to which package, and what `pkg` has to know about them.
//!
//! The system is a directory of its own, `/system/VERSION`, and `/bin`, `/lib`, `/usr` and so on lead
//! into it. `docs/updates.md` says why.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs, io,
    path::Path,
    thread,
};

/// What leads into the directory of the version, and where.
pub const LINKS: [(&str, &str); 4] = [
    ("/bin", "bin"),
    ("/sbin", "bin"),
    ("/lib", "lib"),
    ("/usr", "usr"),
];

/// Where a file of a manifest goes in the directory of the version. Settings are None: they are in
/// `/etc`, and `/system/VERSION/etc` only has how they were at first.
pub fn place(path: &str) -> Option<String> {
    LINKS.iter().find_map(|(link, target)| {
        let rest = path.strip_prefix(link)?;
        (rest.is_empty() || rest.starts_with('/')).then(|| format!("{target}{rest}"))
    })
}

pub enum Kind {
    File(u16),
    Link,
}

pub struct Item<'a> {
    /// Below the directory of the version, such as `bin/ls`.
    pub path: &'a str,
    pub kind: Kind,
    /// For a link, where it leads.
    pub data: &'a [u8],
}

#[derive(Clone, Default)]
pub struct Package {
    pub version: String,
    pub needs: Vec<String>,
}

/// The package of a file that no manifest names.
fn usual_package(path: &str) -> &'static str {
    const TESTS: [&str; 10] = [
        "power_cut_work",
        "tc",
        "tcf",
        "tcp",
        "tcg",
        "tcgs",
        "sig_demo",
        "rust_host_probe",
        "rustc_metadata_probe",
        "rust_std_probe",
    ];
    let name = path.rsplit('/').next().unwrap_or(path);
    let is_program = path.starts_with("bin/");
    if path.starts_with("usr/share/testdata/")
        || is_program && (name.ends_with("_check") || TESTS.contains(&name))
    {
        "ristux-tests"
    } else if path.starts_with("boot/") {
        "ristux-kernel"
    } else {
        "ristux"
    }
}

/// Gives each file to a package. `named` are those that a manifest names.
pub fn sort<'a>(
    items: Vec<Item<'a>>,
    named: &BTreeMap<String, String>,
) -> BTreeMap<String, Vec<Item<'a>>> {
    let mut sorted: BTreeMap<String, Vec<Item>> = BTreeMap::new();
    for item in items {
        let of = |path: &str| named.get(path).cloned();
        // A link belongs to what it stands for, if that is beside it.
        let target = match item.kind {
            Kind::Link => std::str::from_utf8(item.data).ok().and_then(|target| {
                let dir = item.path.rsplit_once('/').map_or("", |(dir, _)| dir);
                of(&format!("{dir}/{target}"))
            }),
            Kind::File(_) => None,
        };
        let package = of(item.path)
            .or(target)
            .unwrap_or_else(|| usual_package(item.path).to_owned());
        sorted.entry(package).or_default().push(item);
    }
    sorted
}

/// A line for each file: `f MODE SUM PATH` or `l TARGET PATH`, with a tab between the parts. The sum of
/// all of them is the identity of a package. `programs/src/bin/pkg` makes the same.
fn listing(items: &[Item]) -> Vec<String> {
    let line = |item: &Item| match item.kind {
        Kind::File(mode) => format!("f\t{mode:o}\t{}\t{}", sha256(item.data), item.path),
        Kind::Link => format!("l\t{}\t{}", String::from_utf8_lossy(item.data), item.path),
    };
    let size = items.len().div_ceil(8).max(1);
    let mut lines: Vec<String> = thread::scope(|scope| {
        let parts: Vec<_> = items
            .chunks(size)
            .map(|part| scope.spawn(move || part.iter().map(line).collect::<Vec<_>>()))
            .collect();
        let parts = parts.into_iter();
        parts.flat_map(|part| part.join().expect("sum")).collect()
    });
    lines.sort();
    lines
}

fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for letter in text.chars() {
        match letter {
            '"' | '\\' => out.extend(['\\', letter]),
            '\t' => out.push_str("\\t"),
            _ if letter < ' ' => panic!("strange name of a file: {text:?}"),
            _ => out.push(letter),
        }
    }
    out.push('"');
    out
}

/// `packages.json` for a version. With a directory, the packages are written there as archives.
pub fn describe(
    release: &str,
    sorted: &BTreeMap<String, Vec<Item>>,
    known: &BTreeMap<String, Package>,
    output: Option<&Path>,
) -> io::Result<String> {
    let usual = Package {
        version: release.to_owned(),
        needs: Vec::new(),
    };
    let mut text = format!("{{\"version\":{},\"packages\":[", quoted(release));
    // The largest ones first, so that one processor does not have them all at the end.
    let lists: BTreeMap<&String, Vec<String>> = thread::scope(|scope| {
        let parts: Vec<_> = sorted
            .iter()
            .map(|(name, items)| (name, scope.spawn(|| listing(items))))
            .collect();
        let parts = parts.into_iter();
        parts.map(|(name, part)| (name, part.join().expect("sums"))).collect()
    });
    for (index, (name, items)) in sorted.iter().enumerate() {
        let package = known.get(name).unwrap_or(&usual);
        let lines = &lists[name];
        let content = sha256((lines.join("\n") + "\n").as_bytes());
        let comma = if index > 0 { "," } else { "" };
        let size: usize = items.iter().map(|item| item.data.len()).sum();
        // Only what does not belong to the system can be removed.
        let extra = if name == "live" { "\"extra\":true," } else { "" };
        let needs: Vec<String> = package.needs.iter().map(|name| quoted(name)).collect();
        let files: Vec<String> = lines.iter().map(|line| quoted(line)).collect();
        write!(
            text,
            "{comma}\n{{\"name\":{},\"version\":{},\"content\":\"{content}\",\"size\":{size},\
             \"needs\":[{}],{extra}\"files\":[\n{}]}}",
            quoted(name),
            quoted(&package.version),
            needs.join(","),
            files.join(",\n")
        )
        .expect("text");
        if let Some(dir) = output {
            fs::write(dir.join(format!("{name}.tar")), archive(items))?;
        }
    }
    text.push_str("\n]}\n");
    Ok(text)
}

/// A tar archive with nothing in it that differs between two builds of the same.
fn archive(items: &[Item]) -> Vec<u8> {
    fn put(out: &mut Vec<u8>, name: &str, mode: u16, kind: u8, link: &str, data: &[u8]) {
        let mut header = [0u8; 512];
        let mut set = |at: usize, bytes: &[u8]| header[at..at + bytes.len()].copy_from_slice(bytes);
        set(0, &name.as_bytes()[..name.len().min(100)]);
        set(100, format!("{mode:07o}").as_bytes());
        set(108, b"0000000");
        set(116, b"0000000");
        set(124, format!("{:011o}", data.len()).as_bytes());
        set(136, b"00000000001");
        set(148, b"        ");
        set(156, &[kind]);
        set(157, &link.as_bytes()[..link.len().min(100)]);
        set(257, b"ustar  ");
        let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(512), 0);
    }
    let mut paths = BTreeSet::new();
    let mut order: Vec<&Item> = items.iter().collect();
    order.sort_by_key(|item| item.path);
    let mut out = Vec::new();
    for item in order {
        assert!(paths.insert(item.path), "{} is there twice", item.path);
        let (mode, kind, link, data) = match item.kind {
            Kind::File(mode) => (mode, b'0', "", item.data),
            Kind::Link => {
                let target = std::str::from_utf8(item.data).expect("target of a link");
                (0o777, b'2', target, &[][..])
            }
        };
        // Long names come before, as GNU does it.
        for (letter, long) in [(b'L', item.path), (b'K', link)] {
            if long.len() > 100 {
                let text = [long.as_bytes(), &[0]].concat();
                put(&mut out, "././@LongLink", 0o644, letter, "", &text);
            }
        }
        put(&mut out, item.path, mode, kind, link, data);
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// SHA-256, because this program has no crates.
pub fn sha256(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut step = |block: &[u8]| {
        let mut words = [0u32; 64];
        for (word, bytes) in words.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes(bytes.try_into().expect("four bytes"));
        }
        for i in 16..64 {
            let (a, b) = (words[i - 15], words[i - 2]);
            let small = a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3);
            let large = b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10);
            words[i] = words[i - 16]
                .wrapping_add(small)
                .wrapping_add(words[i - 7])
                .wrapping_add(large);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (key, word) in K.iter().zip(words) {
            let first = h
                .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(*key)
                .wrapping_add(word);
            let second = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
                .wrapping_add((a & b) ^ (a & c) ^ (b & c));
            (h, g, f, e) = (g, f, e, d.wrapping_add(first));
            (d, c, b, a) = (c, b, a, first.wrapping_add(second));
        }
        for (old, new) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *old = old.wrapping_add(new);
        }
    };
    let blocks = data.chunks_exact(64);
    let mut last = blocks.remainder().to_vec();
    blocks.for_each(&mut step);
    last.push(0x80);
    while last.len() % 64 != 56 {
        last.push(0);
    }
    last.extend((data.len() as u64 * 8).to_be_bytes());
    last.chunks_exact(64).for_each(&mut step);
    state.iter().map(|word| format!("{word:08x}")).collect()
}
