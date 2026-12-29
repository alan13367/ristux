//! The programs that the GPU runs for each pixel, and the few instructions that they consist of.
//!
//! Sixteen pixels go through a program at once, so a value takes two registers of 32 bytes. The
//! layout of the instructions is that of graphics version 12 ("Execution Unit ISA", and
//! `brw_eu_inst.h` in Mesa). A program waits by itself for results that it needs: see `Wait`.

/// One instruction, 16 bytes
pub type Code = [u8; 16];

/// Kinds of numbers
#[derive(Clone, Copy)]
enum Kind {
    /// 16 bits without a sign
    Short = 1,
    Int = 6,
    Float = 10,
}

/// What has to be done before an instruction starts.
#[derive(Clone, Copy)]
enum Wait {
    Nothing,
    /// The instruction before it, and thus all before that, apart from messages
    Last,
    /// A message with this number has brought its answer.
    Answer(u8),
}

impl Wait {
    fn byte(self) -> u8 {
        match self {
            Self::Nothing => 0,
            Self::Last => 1,
            Self::Answer(number) => 0x20 | number,
        }
    }
}

/// A place in a register, and how to go on from there.
#[derive(Clone, Copy)]
struct Operand {
    register: u8,
    /// In bytes
    start: u8,
    kind: Kind,
    /// Whether it is a register for calculating, or a special one
    is_general: bool,
    /// The steps between numbers, as the hardware has them
    step: u8,
    region: u8,
}

/// All sixteen values from a register on
const fn all(register: u8, kind: Kind) -> Operand {
    Operand {
        register,
        start: 0,
        kind,
        is_general: true,
        step: 1,
        region: 0x46,
    }
}

/// The same value for all pixels
const fn one(register: u8, number: u8, kind: Kind) -> Operand {
    Operand {
        start: number * 4,
        step: 0,
        region: 0,
        ..all(register, kind)
    }
}

/// Four of each eight short numbers
const fn half(register: u8, number: u8) -> Operand {
    Operand {
        start: number * 2,
        region: 0x44,
        ..all(register, Kind::Short)
    }
}

impl Operand {
    fn bytes(self) -> [u8; 2] {
        let place = self.start << 3 | u8::from(self.is_general) << 2 | self.step;
        [place, self.register]
    }
}

const MOVE: u8 = 0x61;
const SELECT: u8 = 0x62;
const ADD: u8 = 0x40;
const MULTIPLY: u8 = 0x41;
/// Which one `SELECT` takes
const LARGER: u8 = 4;
const SMALLER: u8 = 5;

/// Sixteen numbers at once
const SIXTEEN: u8 = 4;

fn calculate(operation: u8, wait: Wait, to: Operand, a: Operand, b: Option<Operand>) -> Code {
    compare(operation, wait, to, a, b, 0)
}

fn compare(
    operation: u8,
    wait: Wait,
    to: Operand,
    a: Operand,
    b: Option<Operand>,
    condition: u8,
) -> Code {
    let mut code = [0; 16];
    (code[0], code[1], code[2]) = (operation, wait.byte(), SIXTEEN);
    (code[4], code[5]) = ((to.kind as u8) << 4, a.kind as u8);
    [code[6], code[7]] = to.bytes();
    [code[8], code[9]] = a.bytes();
    code[10] = a.region;
    if let Some(b) = b {
        code[11] = condition << 4 | b.kind as u8;
        [code[12], code[13]] = b.bytes();
        code[14] = b.region;
    }
    code
}

/// The hardware gives the places of four squares with four pixels each. This makes those of all
/// pixels in register 2: four numbers for x, four for y, and so on.
const PLACES: Code = [
    0x40, 0, 0x05, 0x80, 0x10, 0x81, 0x05, 2, 0x44, 1, 0x14, 0x04, 0x10, 0x10, 0x00, 0x11,
];

/// Reads a pixel of a picture at a place in whole numbers. The answer has four values.
fn load(message: u8, picture: u8, to: u8, x: u8, y: u8) -> Code {
    // It waits for the last instruction, and gets a number of its own.
    let wait = 0x90 | message;
    [
        0x31,
        wait,
        SIXTEEN,
        0,
        0,
        0,
        0x44,
        to,
        0x14,
        x,
        picture << 1,
        0x20,
        0x14,
        y,
        0x68,
        0x01,
    ]
}

/// Reads a picture between its pixels, at a place in pixels. The answer has one value or two.
fn read(message: u8, picture: u8, (to, values): (u8, u8), x: u8, y: u8) -> Code {
    let mut code = load(message, picture, to, x, y);
    (code[6], code[14]) = (values << 4 | 4, 0);
    code
}

/// The same number for all pixels
fn number(to: u8, value: f32) -> Code {
    let mut code = [0; 16];
    (code[0], code[1], code[2]) = (MOVE, Wait::Last.byte(), SIXTEEN);
    (code[4], code[5], code[6], code[7]) = (0x20, 0x42, 5, to);
    code[12..].copy_from_slice(&value.to_le_bytes());
    code
}

fn wait_for_answer(message: u8) -> Code {
    let mut code = [0; 16];
    (code[0], code[1], code[3], code[6]) = (0x01, 0x20 | message, 0x80, 1);
    code
}

/// The accumulator has to be empty at the end.
const TIDY: Code = [
    0x61, 0x01, SIXTEEN, 0x80, 0xa0, 0x4a, 0x01, 0x20, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// Gives the color in the registers from `COLOR` on to the picture, and ends the program.
const FINISH: Code = [
    0x32, 0x01, SIXTEEN, 0, 0x04, 0, 0, 0, 0x44, COLOR, 0, 0x50, 0, 0, 0xc4, 0,
];
/// Messages that end a program have to be in the last registers.
const COLOR: u8 = 120;

/// The first register with what belongs to a rectangle, two values in each: see `painter::Vertex`.
pub const INPUTS: u8 = 6;

/// One of the eight numbers that belong to a rectangle
fn input(index: u8) -> Operand {
    one(INPUTS + index / 2, 3 + 4 * (index % 2), Kind::Int)
}

/// Puts the place on the screen into registers 0 and 1.
fn find_place(codes: &mut Vec<Code>) {
    codes.push(PLACES);
    for (to, from) in [(0, 0), (1, 4)] {
        let (to, from) = (all(to, Kind::Short), half(2, from));
        codes.push(calculate(MOVE, Wait::Last, to, from, None));
    }
}

/// The place in the source: that on the screen, moved, and kept between two limits.
fn find_source(codes: &mut Vec<Code>) -> (u8, u8) {
    use Kind::{Int, Short};
    find_place(codes);
    for (index, result) in [(0, 10), (1, 12)] {
        let place = all(PLACE + index * 2, Int);
        let result = all(result, Int);
        codes.push(calculate(MOVE, Wait::Last, place, all(index, Short), None));
        codes.push(calculate(
            ADD,
            Wait::Last,
            result,
            place,
            Some(input(index)),
        ));
        for (limit, which) in [(4, LARGER), (6, SMALLER)] {
            let limit = Some(input(limit + index));
            codes.push(compare(SELECT, Wait::Last, result, result, limit, which));
        }
    }
    (10, 12)
}

/// Where the places on the screen stay.
const PLACE: u8 = 14;

/// Copies pixels of a picture.
pub fn copy() -> Vec<Code> {
    let mut codes = Vec::new();
    let (x, y) = find_source(&mut codes);
    codes.extend([load(0, 1, COLOR, x, y), wait_for_answer(0), TIDY, FINISH]);
    codes
}

/// Copies them with the opacity that a second picture has.
pub fn copy_with_mask() -> Vec<Code> {
    use Kind::{Float, Int};
    let mut codes = Vec::new();
    let (x, y) = find_source(&mut codes);
    codes.push(load(0, 1, 20, x, y));
    for index in [0, 1] {
        let place = all(PLACE + index * 2, Int);
        let input = Some(input(2 + index));
        codes.push(calculate(
            ADD,
            Wait::Last,
            all(28 + index * 2, Int),
            place,
            input,
        ));
    }
    codes.extend([load(1, 2, 32, 28, 30), wait_for_answer(0)]);
    for color in 0..4 {
        let wait = if color == 0 {
            Wait::Answer(1)
        } else {
            Wait::Nothing
        };
        let (to, from) = (all(COLOR + color * 2, Float), all(20 + color * 2, Float));
        let opacity = Some(all(32 + 3 * 2, Float));
        codes.push(calculate(MULTIPLY, wait, to, from, opacity));
    }
    codes.extend([TIDY, FINISH]);
    codes
}

/// Reads a film, whose brightness is in one picture and whose colors are in another with half of the
/// width and height. The factors are those of `film::Colors`. The first two numbers of a rectangle
/// are how far the pixels are from each other in the film, and the next two where the first one is.
pub fn film(factors: [[f32; 4]; 3]) -> Vec<Code> {
    use Kind::{Float, Short};
    let of_rectangle = |index| Operand {
        kind: Float,
        ..input(index)
    };
    let float = |register| all(register, Float);
    let last = |operation, to, a, b| calculate(operation, Wait::Last, float(to), a, Some(b));
    // The places in both pictures, what was read there, and room for calculating
    const BRIGHT: [u8; 2] = [14, 16];
    const COLORS: [u8; 2] = [18, 20];
    const FILM: [u8; 3] = [22, 24, 26];
    const REST: u8 = 28;
    const FACTOR: u8 = 30;
    let mut codes = Vec::new();
    find_place(&mut codes);
    for index in 0..2 {
        let (bright, color) = (BRIGHT[index], COLORS[index]);
        let place = all(index as u8, Short);
        codes.push(calculate(MOVE, Wait::Last, float(bright), place, None));
        for (operation, number) in [(MULTIPLY, index), (ADD, 2 + index)] {
            let number = of_rectangle(number as u8);
            codes.push(last(operation, bright, float(bright), number));
        }
        codes.push(number(FACTOR, 0.5));
        codes.push(last(MULTIPLY, color, float(bright), float(FACTOR)));
    }
    // Colors belong to the left one of two pixels, not to the middle between them.
    codes.push(number(FACTOR, 0.25));
    codes.push(last(ADD, COLORS[0], float(COLORS[0]), float(FACTOR)));
    codes.extend([
        read(0, 1, (FILM[0], 1), BRIGHT[0], BRIGHT[1]),
        read(1, 2, (FILM[1], 2), COLORS[0], COLORS[1]),
        wait_for_answer(0),
        wait_for_answer(1),
    ]);
    for (index, [bright, blue, red, more]) in factors.into_iter().enumerate() {
        let to = COLOR + index as u8 * 2;
        codes.push(number(to, more));
        for (from, factor) in FILM.into_iter().zip([bright, blue, red]) {
            codes.push(number(FACTOR, factor));
            codes.push(last(MULTIPLY, REST, float(from), float(FACTOR)));
            codes.push(last(ADD, to, float(to), float(REST)));
        }
    }
    codes.extend([number(COLOR + 6, 1.0), TIDY, FINISH]);
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(text: &str) -> Code {
        let bytes = text.split(' ').map(|it| u8::from_str_radix(it, 16));
        bytes
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap()
    }

    /// What the compiler of Mesa makes of the same instructions for this GPU, from `INTEL_DEBUG=hex`
    #[test]
    fn instructions_are_those_of_mesa() {
        use Kind::{Float, Int, Short};
        let two = Wait::Last;
        assert_eq!(
            PLACES,
            code("40 00 05 80 10 81 05 02 44 01 14 04 10 10 00 11")
        );
        assert_eq!(
            calculate(MOVE, Wait::Nothing, all(1, Short), half(2, 4), None),
            code("61 00 04 00 10 01 05 01 45 02 44 00 00 00 00 00")
        );
        assert_eq!(
            calculate(ADD, two, all(13, Int), all(11, Int), Some(one(7, 7, Int))),
            code("40 01 04 00 60 06 05 0d 05 0b 46 06 e4 07 00 00")
        );
        let limit = Some(one(8, 7, Int));
        assert_eq!(
            compare(SELECT, two, all(15, Int), all(13, Int), limit, LARGER),
            code("62 01 04 00 60 06 05 0f 05 0d 46 46 e4 08 00 00")
        );
        let limit = Some(one(9, 7, Int));
        assert_eq!(
            compare(SELECT, two, all(19, Int), all(15, Int), limit, SMALLER),
            code("62 01 04 00 60 06 05 13 05 0f 46 56 e4 09 00 00")
        );
        let factor = Some(all(34, Float));
        assert_eq!(
            calculate(
                MULTIPLY,
                Wait::Answer(1),
                all(120, Float),
                all(20, Float),
                factor
            ),
            code("41 21 04 00 a0 0a 05 78 05 14 46 0a 05 22 46 00")
        );
        assert_eq!(
            load(0, 1, 120, 17, 19),
            code("31 90 04 00 00 00 44 78 14 11 02 20 14 13 68 01")
        );
        let mut ones = number(126, 1.0);
        ones[1] = Wait::Nothing.byte();
        assert_eq!(
            ones,
            code("61 00 04 00 20 42 05 7e 00 00 00 00 00 00 80 3f")
        );
        assert_eq!(
            read(0, 1, (122, 1), 13, 19),
            code("31 90 04 00 00 00 14 7a 14 0d 02 20 14 13 00 01")
        );
        assert_eq!(
            read(1, 2, (15, 2), 13, 19)[4..11],
            code("31 41 04 00 00 00 24 0f 14 0d 04 22 14 13 00 01")[4..11]
        );
        assert_eq!(
            wait_for_answer(0),
            code("01 20 00 80 00 00 01 00 00 00 00 00 00 00 00 00")
        );
        assert_eq!(
            TIDY,
            code("61 01 04 80 a0 4a 01 20 00 00 00 00 00 00 00 00")
        );
        assert_eq!(
            FINISH,
            code("32 01 04 00 04 00 00 00 44 78 00 50 00 00 c4 00")
        );
    }
}
