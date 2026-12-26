//! Decimal numbers of any length.

use std::cmp::Ordering;

const BASE: u64 = 1_000_000_000;
const DIGITS: usize = 9;

/// `int / 10^scale`, where `int` is stored in groups of nine digits, the lowest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Num {
    is_negative: bool,
    int: Vec<u32>,
    pub scale: usize,
}

fn trim(int: &mut Vec<u32>) {
    while int.last() == Some(&0) {
        int.pop();
    }
}

fn compare(a: &[u32], b: &[u32]) -> Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn sum(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut result = Vec::with_capacity(a.len().max(b.len()) + 1);
    let mut carry = 0;
    for at in 0..a.len().max(b.len()) {
        let value =
            carry + u64::from(*a.get(at).unwrap_or(&0)) + u64::from(*b.get(at).unwrap_or(&0));
        result.push((value % BASE) as u32);
        carry = value / BASE;
    }
    if carry > 0 {
        result.push(carry as u32);
    }
    result
}

/// `a - b`, where `b` is not larger.
fn difference(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut result = Vec::with_capacity(a.len());
    let mut borrow = 0;
    for (at, digit) in a.iter().enumerate() {
        let value = i64::from(*digit) - borrow - i64::from(*b.get(at).unwrap_or(&0));
        borrow = i64::from(value < 0);
        result.push((value + borrow * BASE as i64) as u32);
    }
    trim(&mut result);
    result
}

fn product(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut result = vec![0; a.len() + b.len()];
    for (at, x) in a.iter().enumerate() {
        let mut carry = 0;
        for (place, y) in result[at..]
            .iter_mut()
            .zip(b.iter().chain(std::iter::repeat(&0)))
        {
            let value = u64::from(*place) + u64::from(*x) * u64::from(*y) + carry;
            *place = (value % BASE) as u32;
            carry = value / BASE;
        }
    }
    trim(&mut result);
    result
}

fn times(a: &[u32], factor: u32) -> Vec<u32> {
    product(a, &[factor])
}

/// Divides by a small number, and gives the rest too.
fn split_small(a: &[u32], by: u32) -> (Vec<u32>, u32) {
    let mut rest = 0;
    let mut result = vec![0; a.len()];
    for (at, digit) in a.iter().enumerate().rev() {
        let value = rest * BASE + u64::from(*digit);
        result[at] = (value / u64::from(by)) as u32;
        rest = value % u64::from(by);
    }
    trim(&mut result);
    (result, rest as u32)
}

/// Division as on paper, with groups as the digits.
fn split(a: &[u32], b: &[u32]) -> (Vec<u32>, Vec<u32>) {
    if compare(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    if let [by] = b {
        let (result, rest) = split_small(a, *by);
        return (result, if rest == 0 { Vec::new() } else { vec![rest] });
    }
    // With a large first digit, guesses are at most two too large.
    let factor = (BASE / (u64::from(b[b.len() - 1]) + 1)) as u32;
    let (a, b) = (times(a, factor), times(b, factor));
    let len = b.len();
    let mut rest = a;
    rest.push(0);
    if rest.len() == len {
        rest.push(0);
    }
    let count = rest.len() - len;
    let mut result = vec![0; count];
    let first = u64::from(b[len - 1]);
    for at in (0..count).rev() {
        let top = u64::from(rest[at + len]) * BASE + u64::from(rest[at + len - 1]);
        let mut guess = (top / first).min(BASE - 1);
        let mut left = top - guess * first;
        while left < BASE
            && guess * u64::from(b[len - 2]) > left * BASE + u64::from(rest[at + len - 2])
        {
            guess -= 1;
            left += first;
        }
        let (mut borrow, mut carry) = (0_i64, 0);
        for index in 0..=len {
            let part = guess * u64::from(*b.get(index).unwrap_or(&0)) + carry;
            carry = part / BASE;
            let value = i64::from(rest[at + index]) - (part % BASE) as i64 - borrow;
            borrow = i64::from(value < 0);
            rest[at + index] = (value + borrow * BASE as i64) as u32;
        }
        if borrow > 0 {
            guess -= 1;
            let mut carry = 0;
            for index in 0..=len {
                let value =
                    u64::from(rest[at + index]) + u64::from(*b.get(index).unwrap_or(&0)) + carry;
                rest[at + index] = (value % BASE) as u32;
                carry = value / BASE;
            }
        }
        result[at] = guess as u32;
    }
    trim(&mut result);
    trim(&mut rest);
    (result, split_small(&rest, factor).0)
}

fn power_of_ten(count: usize) -> Vec<u32> {
    let mut int = vec![0; count / DIGITS];
    int.push(10_u32.pow((count % DIGITS) as u32));
    int
}

fn shift_up(int: &[u32], count: usize) -> Vec<u32> {
    if int.is_empty() || count == 0 {
        return int.to_vec();
    }
    let mut result = vec![0; count / DIGITS];
    result.extend(times(int, 10_u32.pow((count % DIGITS) as u32)));
    result
}

fn shift_down(int: &[u32], count: usize) -> Vec<u32> {
    let rest = int.get(count / DIGITS..).unwrap_or_default();
    split_small(rest, 10_u32.pow((count % DIGITS) as u32)).0
}

/// How many decimal digits there are.
fn digit_count(int: &[u32]) -> usize {
    int.last().map_or(0, |last| {
        (int.len() - 1) * DIGITS + last.ilog10() as usize + 1
    })
}

impl Num {
    fn new(is_negative: bool, mut int: Vec<u32>, scale: usize) -> Self {
        trim(&mut int);
        Self {
            is_negative: is_negative && !int.is_empty(),
            int,
            scale,
        }
    }

    /// Reads digits with a point in some base. Digits that are too large count as the largest.
    pub fn parse(text: &str, base: u32) -> Self {
        let (whole, part) = text.split_once('.').unwrap_or((text, ""));
        let is_alone = whole.len() + part.len() == 1;
        let digit = |char: char| {
            let digit = char.to_digit(36).unwrap_or(0);
            if is_alone { digit } else { digit.min(base - 1) }
        };
        let read = |text: &str| {
            let mut int = Vec::new();
            for char in text.chars() {
                int = sum(&times(&int, base), &[digit(char)]);
                trim(&mut int);
            }
            int
        };
        if base == 10 && !is_alone {
            let digits: Vec<u8> = whole
                .bytes()
                .chain(part.bytes())
                .map(|byte| if byte.is_ascii_digit() { byte } else { b'9' })
                .collect();
            let int = digits.rchunks(DIGITS).map(|group| {
                group
                    .iter()
                    .fold(0, |value, byte| value * 10 + u32::from(byte - b'0'))
            });
            return Self::new(false, int.collect(), part.len());
        }
        let result = Self::new(false, read(whole), 0);
        if part.is_empty() {
            return result;
        }
        let over = Self::new(false, read(part), 0);
        let under = Self::from(u64::from(base)).power(part.len() as i64, 0);
        result.plus(&over.divided(&under, part.len()))
    }

    pub fn is_zero(&self) -> bool {
        self.int.is_empty()
    }

    pub fn is_negative(&self) -> bool {
        self.is_negative
    }

    /// The number of digits after the point.
    pub fn scale(&self) -> usize {
        self.scale
    }

    /// The number of digits, as `length` counts them.
    pub fn len(&self) -> usize {
        if self.is_zero() {
            self.scale.max(1)
        } else {
            digit_count(&self.int).max(self.scale)
        }
    }

    pub fn negated(&self) -> Self {
        Self::new(!self.is_negative, self.int.clone(), self.scale)
    }

    /// Cuts digits off, or adds zeros.
    pub fn with_scale(&self, scale: usize) -> Self {
        let int = match scale.checked_sub(self.scale) {
            Some(more) => shift_up(&self.int, more),
            None => shift_down(&self.int, self.scale - scale),
        };
        Self::new(self.is_negative, int, scale)
    }

    /// Cuts digits off if there are more.
    fn at_most(self, scale: usize) -> Self {
        if self.scale > scale {
            self.with_scale(scale)
        } else {
            self
        }
    }

    pub fn plus(&self, other: &Self) -> Self {
        let scale = self.scale.max(other.scale);
        let (a, b) = (self.with_scale(scale), other.with_scale(scale));
        if a.is_negative == b.is_negative {
            return Self::new(a.is_negative, sum(&a.int, &b.int), scale);
        }
        match compare(&a.int, &b.int) {
            Ordering::Less => Self::new(b.is_negative, difference(&b.int, &a.int), scale),
            _ => Self::new(a.is_negative, difference(&a.int, &b.int), scale),
        }
    }

    pub fn minus(&self, other: &Self) -> Self {
        self.plus(&other.negated())
    }

    pub fn times(&self, other: &Self, scale: usize) -> Self {
        let whole = Self::new(
            self.is_negative != other.is_negative,
            product(&self.int, &other.int),
            self.scale + other.scale,
        );
        whole.at_most(scale.max(self.scale).max(other.scale))
    }

    /// The divisor must not be zero.
    pub fn divided(&self, by: &Self, scale: usize) -> Self {
        let (up, down) = match (scale + by.scale).checked_sub(self.scale) {
            Some(more) => (shift_up(&self.int, more), by.int.clone()),
            None => (
                self.int.clone(),
                shift_up(&by.int, self.scale - scale - by.scale),
            ),
        };
        Self::new(
            self.is_negative != by.is_negative,
            split(&up, &down).0,
            scale,
        )
    }

    pub fn rest(&self, by: &Self, scale: usize) -> Self {
        let scale_of_rest = self.scale.max(scale + by.scale);
        let whole = self.divided(by, scale);
        self.minus(&whole.times(by, scale_of_rest))
            .with_scale(scale_of_rest)
    }

    pub fn power(&self, exponent: i64, scale: usize) -> Self {
        let mut left = exponent.unsigned_abs();
        let own = self
            .scale
            .saturating_mul(usize::try_from(left).unwrap_or(usize::MAX));
        let scale_of_result = if exponent < 0 {
            scale
        } else {
            own.min(scale.max(self.scale))
        };
        let mut result = Self::from(1);
        let mut factor = self.clone();
        while left > 0 {
            if left & 1 == 1 {
                result = result.times(&factor, usize::MAX);
            }
            left >>= 1;
            if left > 0 {
                factor = factor.times(&factor, usize::MAX);
            }
        }
        if exponent < 0 {
            Self::from(1).divided(&result, scale)
        } else {
            result.at_most(scale_of_result)
        }
    }

    /// The number must not be negative.
    pub fn root(&self, scale: usize) -> Self {
        let scale = scale.max(self.scale);
        let int = self.with_scale(scale * 2).int;
        if int.is_empty() {
            return Self::new(false, int, scale);
        }
        // Newton's method, from above.
        let mut guess = power_of_ten(digit_count(&int).div_ceil(2));
        loop {
            let next = split_small(&sum(&guess, &split(&int, &guess).0), 2).0;
            if compare(&next, &guess) != Ordering::Less {
                return Self::new(false, guess, scale);
            }
            guess = next;
        }
    }

    /// The whole part, if it is not too large.
    pub fn to_int(&self) -> Option<i64> {
        let int = self.with_scale(0).int;
        let value = int.iter().rev().try_fold(0_i64, |value, group| {
            value
                .checked_mul(BASE as i64)?
                .checked_add(i64::from(*group))
        });
        value.map(|value| if self.is_negative { -value } else { value })
    }

    fn decimal(&self) -> String {
        let mut text = String::new();
        for (at, group) in self.int.iter().rev().enumerate() {
            text += &if at == 0 {
                group.to_string()
            } else {
                format!("{group:09}")
            };
        }
        text
    }

    /// The digits in some base.
    pub fn show(&self, base: &Self) -> String {
        let base = base.to_int().unwrap_or(10) as u64;
        if self.is_zero() {
            return String::from("0");
        }
        let sign = if self.is_negative { "-" } else { "" };
        if base == 10 {
            let digits = format!("{:0>1$}", self.decimal(), self.scale);
            let (whole, part) = digits.split_at(digits.len() - self.scale);
            let point = if self.scale > 0 { "." } else { "" };
            return format!("{sign}{whole}{point}{part}");
        }
        // Larger digits are written as decimal numbers with blanks before them.
        let width = (base - 1).to_string().len();
        let show = |digit: u64| match base {
            0..=16 => char::from_digit(digit as u32, 16)
                .unwrap_or('0')
                .to_ascii_uppercase()
                .to_string(),
            _ => format!(" {digit:0width$}"),
        };
        let big = Self::from(base);
        let mut whole = self.with_scale(0);
        whole.is_negative = false;
        let mut rest = Self::new(false, self.int.clone(), self.scale).minus(&whole);
        let mut digits = Vec::new();
        while !whole.is_zero() {
            let next = whole.divided(&big, 0);
            let digit = whole.minus(&next.times(&big, 0));
            digits.push(show(digit.to_int().unwrap_or(0) as u64));
            whole = next;
        }
        let mut text = format!(
            "{sign}{}",
            digits.iter().rev().map(String::as_str).collect::<String>()
        );
        if self.scale > 0 {
            text.push('.');
            // As many digits as the decimal ones are worth.
            let mut reached = Self::from(1);
            let mut is_first = true;
            while digit_count(&reached.int) <= self.scale {
                rest = rest.times(&big, rest.scale);
                let digit = rest.with_scale(0);
                rest = rest.minus(&digit);
                let shown = show(digit.to_int().unwrap_or(0) as u64);
                text += if is_first { shown.trim_start() } else { &shown };
                is_first = false;
                reached = reached.times(&big, 0);
            }
        }
        text
    }
}

impl From<u64> for Num {
    fn from(mut value: u64) -> Self {
        let mut int = Vec::new();
        while value > 0 {
            int.push((value % BASE) as u32);
            value /= BASE;
        }
        Self::new(false, int, 0)
    }
}

impl PartialOrd for Num {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Num {
    fn cmp(&self, other: &Self) -> Ordering {
        let result = self.minus(other);
        match (result.is_zero(), result.is_negative) {
            (true, _) => Ordering::Equal,
            (_, true) => Ordering::Less,
            _ => Ordering::Greater,
        }
    }
}

/// The functions of `-l`. They calculate with more digits, and cut them off at the end.
pub mod functions {
    use super::Num;

    fn half(value: &Num, scale: usize) -> Num {
        value.divided(&Num::from(2), scale)
    }

    /// Adds terms until they do not matter any more.
    fn series(
        first: Num,
        scale: usize,
        mut next: impl FnMut(&Num, u64) -> Num,
        divide: impl Fn(&Num, u64) -> Num,
    ) -> Num {
        let mut term = first.with_scale(scale);
        let mut result = divide(&term, 0);
        for count in 1.. {
            term = next(&term, count);
            let part = divide(&term, count);
            if part.is_zero() {
                break;
            }
            result = result.plus(&part);
        }
        result
    }

    pub fn e(value: &Num, scale: usize) -> Num {
        let whole = value.with_scale(0).to_int().unwrap_or(0).unsigned_abs() as usize;
        // Large results have many digits before the point, and small ones many zeros behind it.
        let work = scale + 10 + whole * 44 / 100;
        let mut small = value.with_scale(work);
        let mut halvings = 0;
        while small.with_scale(1).int != Vec::<u32>::new() {
            small = half(&small, work);
            halvings += 1;
        }
        let mut result = series(
            Num::from(1),
            work,
            |term, count| term.times(&small, 0).divided(&Num::from(count), work),
            |term, _| term.clone(),
        );
        for _ in 0..halvings {
            result = result.times(&result, 0).with_scale(work);
        }
        result.with_scale(scale)
    }

    pub fn l(value: &Num, scale: usize) -> Num {
        if value.is_zero() || value.is_negative() {
            // What the original answers.
            return Num::from(1)
                .minus(&Num::from(10).power(scale as i64, 0))
                .with_scale(scale);
        }
        let work = scale + 10 + value.len() / 10;
        let mut near = value.with_scale(work.max(value.scale));
        let mut factor = Num::from(2);
        let (two, low) = (Num::from(2), Num::parse(".9", 10));
        let high = Num::parse("1.1", 10);
        while near > high || near < low {
            near = near.root(work.max(near.scale));
            factor = factor.times(&two, 0);
        }
        let one = Num::from(1);
        let ratio = near.minus(&one).divided(&near.plus(&one), work);
        let square = ratio.times(&ratio, 0).with_scale(work);
        let sum = series(
            ratio,
            work,
            |term, _| term.times(&square, 0).with_scale(work),
            |term, count| term.divided(&Num::from(2 * count + 1), work),
        );
        sum.times(&factor, 0).with_scale(scale)
    }

    /// The angle whose tangent is `value`.
    pub fn a(value: &Num, scale: usize) -> Num {
        let work = scale + 10;
        let one = Num::from(1);
        let mut near = value.with_scale(work.max(value.scale));
        let mut factor = one.clone();
        let limit = Num::parse(".1", 10);
        // atan(x) = 2 * atan(x / (1 + sqrt(1 + x^2)))
        while near > limit || near.negated() > limit {
            let root = near.times(&near, 0).plus(&one).root(work);
            near = near.divided(&root.plus(&one), work);
            factor = factor.times(&Num::from(2), 0);
        }
        let square = near.times(&near, 0).with_scale(work).negated();
        let sum = series(
            near,
            work,
            |term, _| term.times(&square, 0).with_scale(work),
            |term, count| term.divided(&Num::from(2 * count + 1), work),
        );
        sum.times(&factor, 0).with_scale(scale)
    }

    pub fn s(value: &Num, scale: usize) -> Num {
        let work = scale + 10 + value.with_scale(0).len();
        let quarter = a(&Num::from(1), work + 5).times(&Num::from(2), 0);
        // How many quarters of the circle are left out.
        let turns = value.divided(&quarter, 0);
        let rest = value
            .with_scale(work.max(value.scale))
            .minus(&turns.times(&quarter, usize::MAX))
            .with_scale(work);
        let square = rest.times(&rest, 0).with_scale(work).negated();
        let quadrant = turns
            .rest(&Num::from(4), 0)
            .to_int()
            .unwrap_or(0)
            .rem_euclid(4);
        let odd = quadrant % 2;
        let first = if odd == 1 { Num::from(1) } else { rest.clone() };
        let odd = odd as u64;
        let result = series(
            first,
            work,
            |term, count| {
                let under = (2 * count - odd) * (2 * count + 1 - odd);
                term.times(&square, 0).divided(&Num::from(under), work)
            },
            |term, _| term.clone(),
        );
        let result = result.with_scale(scale);
        if quadrant >= 2 {
            result.negated()
        } else {
            result
        }
    }

    pub fn c(value: &Num, scale: usize) -> Num {
        let work = scale + 10 + value.with_scale(0).len();
        let quarter = a(&Num::from(1), work).times(&Num::from(2), 0);
        s(
            &value.with_scale(work.max(value.scale)).plus(&quarter),
            scale + 5,
        )
        .with_scale(scale)
    }

    /// Bessel's function of an integer order.
    pub fn j(order: &Num, value: &Num, scale: usize) -> Num {
        let mut order = order.to_int().unwrap_or(0);
        let is_turned = order < 0 && order % 2 != 0;
        order = order.abs();
        let whole = value.with_scale(0).to_int().unwrap_or(0).unsigned_abs() as usize;
        let work = scale + 10 + whole + order as usize;
        let middle = half(&value.with_scale(work), work);
        let mut first = Num::from(1);
        for count in 1..=order as u64 {
            first = first.times(&middle, 0).divided(&Num::from(count), work);
        }
        let square = middle.times(&middle, 0).with_scale(work).negated();
        let next = |term: &Num, count: u64| {
            term.times(&square, 0)
                .divided(&Num::from(count * (count + order as u64)), work)
        };
        let result = series(first, work, next, |term, _| term.clone()).with_scale(scale);
        if is_turned { result.negated() } else { result }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(text: &str) -> Num {
        match text.strip_prefix('-') {
            Some(text) => Num::parse(text, 10).negated(),
            None => Num::parse(text, 10),
        }
    }

    fn show(num: &Num) -> String {
        num.show(&Num::from(10))
    }

    #[test]
    fn division_is_the_opposite_of_multiplication() {
        let mut state = 7_u64;
        let mut random = |len: usize| -> Vec<u32> {
            let mut int = Vec::new();
            for _ in 0..len {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                // Digits at the edges find the most errors.
                int.push(match state >> 60 {
                    0..4 => 0,
                    4..8 => BASE as u32 - 1,
                    _ => ((state >> 20) % BASE) as u32,
                });
            }
            trim(&mut int);
            int
        };
        for turn in 0..20_000 {
            let (a, b) = (random(1 + turn % 9), random(1 + turn % 5));
            if b.is_empty() {
                continue;
            }
            let (whole, rest) = split(&a, &b);
            assert_eq!(compare(&rest, &b), Ordering::Less);
            let mut back = sum(&product(&whole, &b), &rest);
            trim(&mut back);
            assert_eq!(back, a);
        }
    }

    #[test]
    fn calculates() {
        assert_eq!(show(&num("10").divided(&num("3"), 5)), "3.33333");
        assert_eq!(show(&num("-7").rest(&num("3"), 0)), "-1");
        assert_eq!(show(&num("2").root(20)), "1.41421356237309504880");
        assert_eq!(show(&num("2").power(-3, 4)), ".1250");
        assert_eq!(show(&functions::a(&num("1"), 20)), ".78539816339744830961");
        assert_eq!(show(&functions::e(&num("1"), 20)), "2.71828182845904523536");
        assert_eq!(show(&functions::l(&num("2"), 20)), ".69314718055994530941");
        assert_eq!(num("255").show(&Num::from(16)), "FF");
        assert_eq!(show(&Num::parse("1010.1", 2)), "10.5");
    }
}
