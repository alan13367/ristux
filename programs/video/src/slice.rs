//! What comes before the blocks of each slice of a picture (`slice_header`, chapter 7.3.3).

use crate::{
    Problem, Result,
    bits::Bits,
    parameters::{Film, Group, Order},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// From one picture before
    One = 0,
    /// From two pictures
    Both = 1,
    /// From nothing but itself
    Inside = 2,
}

/// A change in the usual list of pictures that a slice refers to
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Move {
    /// By so many numbers down or up
    Down(u32),
    Up(u32),
    Marked(u32),
}

/// What happens to the pictures that others may refer to (`dec_ref_pic_marking`)
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Keeping {
    /// The number is the distance from this picture.
    Forget(u32),
    ForgetMarked(u32),
    Mark(u32, u32),
    MostMarked(u32),
    ForgetAll,
    MarkThis(u32),
}

/// Factor and distance for Y, Cb, and Cr
pub type Weights = [[i16; 2]; 3];

#[derive(Clone, Debug, PartialEq)]
pub struct Slice {
    /// Of the block that it begins with
    pub first: u32,
    pub kind: Kind,
    pub group: u32,
    pub number: u32,
    /// Nothing refers to a picture before this one (`IDR`).
    pub is_start: bool,
    /// Others can refer to it.
    pub is_kept: bool,
    pub order: [i32; 2],
    pub is_spatial: bool,
    /// How many pictures its two lists have
    pub kept: [usize; 2],
    pub moves: [Vec<Move>; 2],
    /// The logarithms of the unit of factors
    pub units: [u32; 2],
    pub weights: Option<[Vec<Weights>; 2]>,
    /// Without any, the oldest picture is forgotten when there are too many.
    pub keeping: Option<Vec<Keeping>>,
    /// For a picture that others refer to before anything: whether it is marked
    pub is_marked: bool,
    pub start_table: u32,
    pub quality: i32,
    /// How edges are filtered: whether, and two limits
    pub edges: (u32, [i32; 2]),
    /// Where the blocks begin, in bits after the first byte of the part
    pub start: usize,
}

/// The number of the group is needed to read the rest.
pub fn group_of(part: &[u8]) -> Result<u32> {
    let mut bits = Bits::new(part.get(..32).unwrap_or(part));
    bits.short()?;
    bits.short()?;
    bits.short_up_to(255)
}

impl Slice {
    /// Returns nothing for a copy of what was there already.
    pub fn read(part: &[u8], film: &Film, group: &Group) -> Result<Option<Self>> {
        let first_byte = *part.first().ok_or(Problem::Damaged)?;
        let is_start = first_byte & 0x1f == 5;
        let is_kept = first_byte & 0x60 != 0;
        // It is much shorter than this, apart from weights.
        let bits = &mut Bits::new(part.get(..4096).unwrap_or(part));
        let first = bits.short_up_to(film.width * film.height - 1)?;
        let kind = match bits.short_up_to(9)? % 5 {
            0 => Kind::One,
            1 => Kind::Both,
            2 => Kind::Inside,
            _ => return Err(Problem::Unknown),
        };
        if is_start && (kind != Kind::Inside || !is_kept) {
            return Err(Problem::Damaged);
        }
        let group_id = bits.short()?;
        let number = bits.number(film.number_bits)?;
        if is_start {
            bits.short()?;
        }
        let mut order = [0; 2];
        match &film.order {
            Order::Bits(count) => {
                order[0] = bits.number(*count)? as i32;
                if group.has_bottom_order {
                    order[1] = bits.signed()?;
                }
            }
            Order::Usual { never_differs, .. } if !never_differs => {
                order[0] = bits.signed()?;
                if group.has_bottom_order {
                    order[1] = bits.signed()?;
                }
            }
            _ => {}
        }
        if group.has_copies && bits.short()? != 0 {
            return Ok(None);
        }
        let is_spatial = kind == Kind::Both && bits.flag()?;
        let lists = match kind {
            Kind::One => 1,
            Kind::Both => 2,
            Kind::Inside => 0,
        };
        let mut kept = [0; 2];
        if lists > 0 {
            let has_own = bits.flag()?;
            for list in 0..lists {
                let count = match has_own {
                    true => bits.short_up_to(31)? + 1,
                    false => group.kept[list],
                };
                // More are only possible for halves of pictures.
                kept[list] = count.min(16) as usize;
            }
        }
        let mut moves = [Vec::new(), Vec::new()];
        for moves in &mut moves[..lists] {
            if bits.flag()? {
                *moves = read_moves(bits)?;
            }
        }
        let has_weights = match kind {
            Kind::One => group.weighs,
            Kind::Both => group.weighs_both == 1,
            Kind::Inside => false,
        };
        let (mut units, mut weights) = ([0; 2], None);
        if has_weights {
            units[0] = bits.short_up_to(7)?;
            if film.has_color {
                units[1] = bits.short_up_to(7)?;
            }
            let mut both = [Vec::new(), Vec::new()];
            for list in 0..lists {
                for _ in 0..kept[list] {
                    both[list].push(read_weights(bits, units, film.has_color)?);
                }
            }
            weights = Some(both);
        }
        let (mut keeping, mut is_marked) = (None, false);
        if is_kept && is_start {
            // What was not shown yet is shown nevertheless.
            bits.flag()?;
            is_marked = bits.flag()?;
        } else if is_kept && bits.flag()? {
            keeping = Some(read_keeping(bits)?);
        }
        let mut start_table = 0;
        if group.is_arithmetic && lists > 0 {
            start_table = bits.short_up_to(2)?;
        }
        let quality = group.quality + bits.signed_in(51)?;
        if !(0..=51).contains(&quality) {
            return Err(Problem::Damaged);
        }
        let mut edges = (0, [0; 2]);
        if group.has_edge_filter {
            edges.0 = bits.short_up_to(2)?;
            if edges.0 != 1 {
                edges.1 = [bits.signed_in(6)?, bits.signed_in(6)?];
            }
        }
        let mut start = bits.position();
        if group.is_arithmetic {
            start = start.next_multiple_of(8);
        }
        Ok(Some(Self {
            first,
            kind,
            group: group_id,
            number,
            is_start,
            is_kept,
            order,
            is_spatial,
            kept,
            moves,
            units,
            weights,
            keeping,
            is_marked,
            start_table,
            quality,
            edges,
            start,
        }))
    }
}

fn read_moves(bits: &mut Bits) -> Result<Vec<Move>> {
    let mut moves = Vec::new();
    // There are never more than the pictures in a list.
    for _ in 0..=32 {
        let kind = bits.short_up_to(3)?;
        if kind == 3 {
            return Ok(moves);
        }
        let value = bits.short()?;
        moves.push(match kind {
            0 => Move::Down(value.saturating_add(1)),
            1 => Move::Up(value.saturating_add(1)),
            _ => Move::Marked(value),
        });
    }
    Err(Problem::Damaged)
}

fn read_weights(bits: &mut Bits, units: [u32; 2], has_color: bool) -> Result<Weights> {
    let [bright, color] = units.map(|unit| [1 << unit, 0]);
    let mut weights = [bright, color, color];
    let mut read = |weights: &mut [[i16; 2]]| -> Result<()> {
        if bits.flag()? {
            for weight in weights.iter_mut().flatten() {
                *weight = bits.signed_in(128)? as i16;
            }
        }
        Ok(())
    };
    let (bright, colors) = weights.split_at_mut(1);
    read(bright)?;
    if has_color {
        read(colors)?;
    }
    Ok(weights)
}

fn read_keeping(bits: &mut Bits) -> Result<Vec<Keeping>> {
    let mut all = Vec::new();
    for _ in 0..=64 {
        all.push(match bits.short()? {
            0 => return Ok(all),
            1 => Keeping::Forget(bits.short()?.saturating_add(1)),
            2 => Keeping::ForgetMarked(bits.short()?),
            3 => Keeping::Mark(bits.short()?.saturating_add(1), bits.short_up_to(15)?),
            4 => Keeping::MostMarked(bits.short_up_to(16)?),
            5 => Keeping::ForgetAll,
            6 => Keeping::MarkThis(bits.short_up_to(15)?),
            _ => return Err(Problem::Damaged),
        });
    }
    Err(Problem::Damaged)
}
