//! The two codes that `zstd` uses: FSE for numbers of few kinds, and Huffman's for literals.
//! RFC 8878 describes both.

/// Writes bits. Readers begin at the end for most of what this is used for.
#[derive(Default)]
pub struct Bits {
    bytes: Vec<u8>,
    value: u64,
    count: u32,
}

impl Bits {
    /// Adds the lowest `count` bits of `value`, at most 32.
    pub fn add(&mut self, value: u32, count: u32) {
        let value = u64::from(value) & ((1 << count) - 1);
        self.value |= value << self.count;
        self.count += count;
        while self.count >= 8 {
            self.bytes.push(self.value as u8);
            self.value >>= 8;
            self.count -= 8;
        }
    }

    /// Fills the last byte with zeros.
    pub fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.bytes.push(self.value as u8);
        }
        self.bytes
    }

    /// Adds the mark that tells a reader who begins at the end where the bits are.
    pub fn finish_marked(mut self) -> Vec<u8> {
        self.add(1, 1);
        self.finish()
    }
}

/// How often each symbol gets a place in a table with `1 << log` places. -1 is for symbols that
/// are rarer than one place.
pub struct Shares {
    pub shares: Vec<i32>,
    pub log: u32,
}

impl Shares {
    /// For at least two kinds of symbols.
    pub fn new(counts: &[u32], most: u32) -> Self {
        let total: u32 = counts.iter().sum();
        let last = counts.iter().rposition(|it| *it > 0).unwrap_or(0);
        // As big as is worth it for so few symbols, but with room for each of them.
        let needed = (last.max(1).ilog2() + 2).min(total.ilog2() + 1);
        let kinds = counts.iter().filter(|it| **it > 0).count() as u32;
        let least = needed.max(kinds.next_power_of_two().ilog2()).max(5);
        let log = (total.max(2) - 1)
            .ilog2()
            .saturating_sub(2)
            .max(least)
            .min(most);
        let size = 1i64 << log;
        let share = |count: u32| i64::from(count) * size / i64::from(total);
        let mut shares: Vec<i32> = counts[..=last]
            .iter()
            .map(|count| {
                if *count == 0 {
                    0
                } else {
                    share(*count).max(1) as i32
                }
            })
            .collect();
        let mut rest = size as i32 - shares.iter().sum::<i32>();
        // What one place more or less changes, for the symbol where it matters most or least.
        let value = |index: usize, share: i32| {
            f64::from(counts[index]) * (f64::from(share + 1) / f64::from(share)).log2()
        };
        while rest != 0 {
            let all = (0..shares.len()).filter(|it| shares[*it] > 0);
            let best = if rest > 0 {
                all.max_by(|a, b| value(*a, shares[*a]).total_cmp(&value(*b, shares[*b])))
            } else {
                all.filter(|it| shares[*it] > 1)
                    .min_by(|a, b| value(*a, shares[*a] - 1).total_cmp(&value(*b, shares[*b] - 1)))
            };
            let Some(best) = best else {
                break;
            };
            shares[best] += rest.signum();
            rest -= rest.signum();
        }
        Self { shares, log }
    }

    /// How many bits the symbols need, or nothing if one of them has no place.
    pub fn cost(&self, counts: &[u32]) -> Option<f64> {
        let mut bits = 0.0;
        for (symbol, count) in counts.iter().enumerate().filter(|it| *it.1 > 0) {
            let share = self.shares.get(symbol).filter(|it| **it != 0)?.abs();
            bits += f64::from(*count) * (f64::from(self.log) - f64::from(share).log2());
        }
        Some(bits)
    }

    pub fn write(&self) -> Vec<u8> {
        let mut bits = Bits::default();
        bits.add(self.log - 5, 4);
        let mut rest = 1i32 << self.log;
        let mut symbols = self.shares.iter().peekable();
        while rest > 0 {
            let Some(share) = symbols.next() else {
                break;
            };
            // The lowest values need one bit less.
            let most = (rest + 1) as u32;
            let count = most.ilog2() + 1;
            let low = (1 << count) - 1 - most;
            let value = (share + 1) as u32;
            if value < low {
                bits.add(value, count - 1);
            } else if value >= 1 << (count - 1) {
                bits.add(value + low, count);
            } else {
                bits.add(value, count);
            }
            rest -= share.abs();
            if *share == 0 {
                let mut zeros = 0;
                while symbols.next_if(|it| **it == 0).is_some() {
                    zeros += 1;
                    if zeros == 3 {
                        bits.add(3, 2);
                        zeros = 0;
                    }
                }
                bits.add(zeros, 2);
            }
        }
        bits.finish()
    }
}

/// How the state changes with a symbol.
#[derive(Clone, Copy, Default)]
struct Change {
    bits: i64,
    place: i32,
}

/// Encodes symbols with FSE.
pub struct Table {
    states: Vec<u16>,
    changes: Vec<Change>,
    log: u32,
}

impl Table {
    pub fn new(shares: &Shares) -> Self {
        let size = 1usize << shares.log;
        let mut symbols = vec![0u8; size];
        let mut high = size;
        for (symbol, _) in shares.shares.iter().enumerate().filter(|it| *it.1 == -1) {
            high -= 1;
            symbols[high] = symbol as u8;
        }
        let step = (size >> 1) + (size >> 3) + 3;
        let mut at = 0;
        for (symbol, share) in shares.shares.iter().enumerate() {
            for _ in 0..*share {
                symbols[at] = symbol as u8;
                at = (at + step) & (size - 1);
                while at >= high {
                    at = (at + step) & (size - 1);
                }
            }
        }
        // The states of each symbol stand together, in their order.
        let mut starts = Vec::with_capacity(shares.shares.len());
        let mut changes = Vec::with_capacity(shares.shares.len());
        let mut total = 0;
        for share in &shares.shares {
            starts.push(total as usize);
            let count = share.abs();
            changes.push(match count {
                0 => Change::default(),
                1 => Change {
                    bits: (i64::from(shares.log) << 16) - (1 << shares.log),
                    place: total - 1,
                },
                _ => {
                    let most = shares.log - (count as u32 - 1).ilog2();
                    Change {
                        bits: (i64::from(most) << 16) - (i64::from(count) << most),
                        place: total - count,
                    }
                }
            });
            total += count;
        }
        let mut states = vec![0; size];
        for (index, symbol) in symbols.iter().enumerate() {
            let start = &mut starts[usize::from(*symbol)];
            states[*start] = (size + index) as u16;
            *start += 1;
        }
        Self {
            states,
            changes,
            log: shares.log,
        }
    }

    /// The state for the last symbol, which is encoded first.
    pub fn start(&self, symbol: u8) -> u32 {
        let change = self.changes[usize::from(symbol)];
        let bits = (change.bits + (1 << 15)) >> 16;
        let value = (bits << 16) - change.bits;
        self.next(value >> bits, change)
    }

    fn next(&self, value: i64, change: Change) -> u32 {
        self.states[(value as i32 + change.place) as usize].into()
    }

    pub fn encode(&self, out: &mut Bits, state: &mut u32, symbol: u8) {
        let change = self.changes[usize::from(symbol)];
        let bits = (i64::from(*state) + change.bits) >> 16;
        out.add(*state, bits as u32);
        *state = self.next(i64::from(*state >> bits), change);
    }

    pub fn end(&self, out: &mut Bits, state: u32) {
        out.add(state, self.log);
    }
}

/// The longest code for a literal.
const LONGEST: u32 = 11;

/// Finds how long the code for each byte is, for at least two kinds of them.
fn lengths(counts: &[u32; 256]) -> [u8; 256] {
    let mut counts = *counts;
    loop {
        // Nodes point to the one above them. The two rarest ones are always put together.
        let mut nodes: Vec<(u32, usize)> = Vec::with_capacity(512);
        let mut order: Vec<usize> = Vec::with_capacity(256);
        for count in counts {
            nodes.push((count, 0));
        }
        order.extend((0..256).filter(|it| counts[*it] > 0));
        order.sort_by_key(|it| counts[*it]);
        // Both lists are sorted: the symbols, and the nodes that were made.
        let (mut symbols, mut made) = (order.iter().copied().peekable(), 256);
        for _ in 1..order.len() {
            let mut least = || match (symbols.peek(), nodes.get(made)) {
                (Some(symbol), Some(node)) if nodes[*symbol].0 > node.0 => {
                    made += 1;
                    made - 1
                }
                (None, _) => {
                    made += 1;
                    made - 1
                }
                _ => symbols.next().unwrap_or_default(),
            };
            let (a, b) = (least(), least());
            let above = nodes.len();
            nodes.push((nodes[a].0 + nodes[b].0, 0));
            nodes[a].1 = above;
            nodes[b].1 = above;
        }
        let mut depths = vec![0u8; nodes.len()];
        for index in (256..nodes.len() - 1).rev() {
            depths[index] = depths[nodes[index].1] + 1;
        }
        let mut lengths = [0; 256];
        for symbol in order {
            lengths[symbol] = depths[nodes[symbol].1] + 1;
        }
        if u32::from(lengths.into_iter().max().unwrap_or(0)) <= LONGEST {
            return lengths;
        }
        // Rare ones get shorter codes when all counts are closer to each other.
        for count in counts.iter_mut().filter(|it| **it > 0) {
            *count = *count / 2 + 1;
        }
    }
}

/// Encodes literals. Returns nothing if that does not make them smaller. `parts` is 1 or 4.
pub fn huffman(literals: &[u8], parts: usize) -> Option<Vec<u8>> {
    let mut counts = [0u32; 256];
    for byte in literals {
        counts[usize::from(*byte)] += 1;
    }
    let last = counts.iter().rposition(|it| *it > 0)?;
    if counts.iter().filter(|it| **it > 0).count() < 2 {
        return None;
    }
    let lengths = lengths(&counts);
    let needed: u64 = (0..256)
        .map(|it| u64::from(counts[it]) * u64::from(lengths[it]))
        .sum();
    if needed / 8 >= literals.len() as u64 {
        return None;
    }
    let most = lengths.into_iter().max().unwrap_or(0);
    let weight = |length: u8| if length == 0 { 0 } else { most + 1 - length };
    let weights: Vec<u8> = lengths[..last].iter().map(|it| weight(*it)).collect();
    let mut out = tree(&weights)?;
    // The codes, in the order that readers expect.
    let mut firsts = [0u32; LONGEST as usize + 2];
    let mut value = 0;
    for length in (1..=usize::from(most)).rev() {
        firsts[length] = value;
        value += lengths
            .iter()
            .filter(|it| usize::from(**it) == length)
            .count() as u32;
        value >>= 1;
    }
    let mut codes = [(0, 0); 256];
    for (symbol, length) in lengths.into_iter().enumerate().filter(|it| it.1 > 0) {
        codes[symbol] = (firsts[usize::from(length)], u32::from(length));
        firsts[usize::from(length)] += 1;
    }
    let encode = |part: &[u8]| {
        let mut bits = Bits::default();
        for byte in part.iter().rev() {
            let (code, length) = codes[usize::from(*byte)];
            bits.add(code, length);
        }
        bits.finish_marked()
    };
    if parts == 1 {
        out.extend(encode(literals));
    } else {
        let parts: Vec<Vec<u8>> = literals
            .chunks(literals.len().div_ceil(4))
            .map(encode)
            .collect();
        for part in &parts[..3] {
            out.extend_from_slice(&u16::try_from(part.len()).ok()?.to_le_bytes());
        }
        parts.iter().for_each(|part| out.extend_from_slice(part));
    }
    Some(out)
}

/// Writes how long the codes are, in the shorter of two ways.
fn tree(weights: &[u8]) -> Option<Vec<u8>> {
    let mut counts = [0u32; LONGEST as usize + 2];
    for weight in weights {
        counts[usize::from(*weight)] += 1;
    }
    let plain = (weights.len() <= 128).then(|| {
        let mut plain = vec![127 + weights.len() as u8];
        plain.extend(
            weights
                .chunks(2)
                .map(|it| it[0] << 4 | it.get(1).unwrap_or(&0)),
        );
        plain
    });
    if weights.len() < 3 || counts.iter().filter(|it| **it > 0).count() < 2 {
        return plain;
    }
    let shares = Shares::new(&counts, 6);
    let table = Table::new(&shares);
    let mut bits = Bits::default();
    // Two states take turns, and the first one has the first weight.
    let mut states = [None, None];
    for (index, weight) in weights.iter().enumerate().rev() {
        match &mut states[index % 2] {
            Some(state) => table.encode(&mut bits, state, *weight),
            state => *state = Some(table.start(*weight)),
        }
    }
    table.end(&mut bits, states[1]?);
    table.end(&mut bits, states[0]?);
    let mut packed = vec![0];
    packed.extend(shares.write());
    packed.extend(bits.finish_marked());
    let len = packed.len() - 1;
    packed[0] = len as u8;
    match plain {
        Some(plain) if len >= 128 || plain.len() <= packed.len() => Some(plain),
        _ => (len < 128).then_some(packed),
    }
}
