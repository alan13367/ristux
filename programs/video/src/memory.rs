//! Which pictures are kept because others refer to them, and in which order: chapters 8.2.1, 8.2.4,
//! and 8.2.5.

use crate::{
    Problem, Result,
    parameters::{Film, Order},
    slice::{Keeping, Kind, Move, Slice},
};

/// A picture that others can refer to. `P` is where its pixels are.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept<P> {
    pub picture: P,
    pub number: u32,
    /// When it is shown: its upper and its lower half
    pub order: [i32; 2],
    /// It stays until the stream says otherwise, and has this number.
    pub mark: Option<u32>,
}

impl<P> Kept<P> {
    fn time(&self) -> i32 {
        self.order[0].min(self.order[1])
    }
}

/// The numbers of the last pictures, from which those of the next follow
#[derive(Clone, Copy, Debug, Default)]
struct Before {
    number: u32,
    /// Of the last one that others refer to
    kept_number: u32,
    turns: i64,
    high: i32,
    low: i32,
    /// The stream has forgotten everything after that picture.
    has_forgotten: bool,
}

/// All pictures that are kept
pub struct Memory<P> {
    pub kept: Vec<Kept<P>>,
    /// How often the order of pictures has begun again
    pub era: u64,
    most_marked: Option<u32>,
    before: Before,
}

impl<P: Clone + PartialEq> Memory<P> {
    pub fn new() -> Self {
        Self {
            kept: Vec::new(),
            era: 0,
            most_marked: None,
            before: Before::default(),
        }
    }

    /// Numbers start again after the largest one. Older pictures get those before 0.
    fn age(kept: &Kept<P>, number: u32) -> i64 {
        i64::from(number) - i64::from(kept.number)
    }

    fn distance(kept: &Kept<P>, number: u32, film: &Film) -> i64 {
        Self::age(kept, number).rem_euclid(1 << film.number_bits)
    }

    /// Prepares for a new picture, and says when it is shown.
    pub fn begin(&mut self, slice: &Slice, film: &Film) -> Result<[i32; 2]> {
        if slice.is_start {
            self.restart();
        } else {
            self.fill_gap(slice, film);
        }
        self.find_order(slice, film)
    }

    /// Forgets all pictures.
    pub fn restart(&mut self) {
        self.kept.clear();
        self.before = Before::default();
        self.era += 1;
    }

    /// If numbers are missing, those pictures push out others as if they had been there. There is
    /// nothing to refer to, so the last one takes their places.
    fn fill_gap(&mut self, slice: &Slice, film: &Film) {
        let most = 1 << film.number_bits;
        let last = self.before.kept_number;
        if slice.number == last || slice.number == (last + 1) % most {
            return;
        }
        let missing = (slice.number + most - last - 1) % most;
        let Some(copy) = self.kept.last().cloned() else {
            return;
        };
        for back in (1..=missing.min(film.most_kept as u32)).rev() {
            let number = (slice.number + most - back) % most;
            self.make_room(number, film);
            self.kept.push(Kept {
                number,
                mark: None,
                ..copy.clone()
            });
        }
        self.before.kept_number = (slice.number + most - 1) % most;
    }

    fn find_order(&mut self, slice: &Slice, film: &Film) -> Result<[i32; 2]> {
        let before = self.before;
        let most = 1_i64 << film.number_bits;
        let has_turned = before.number > slice.number && !before.has_forgotten;
        let turns = match slice.is_start || before.has_forgotten {
            true => 0,
            false => before.turns + if has_turned { most } else { 0 },
        };
        self.before.turns = turns;
        let order = match &film.order {
            Order::Bits(bits) => {
                let most = 1_i32 << bits;
                let low = slice.order[0];
                let (old_high, old_low) = match slice.is_start {
                    true => (0, 0),
                    false => (before.high, before.low),
                };
                let high = if low < old_low && old_low - low >= most / 2 {
                    old_high.checked_add(most)
                } else if low > old_low && low - old_low > most / 2 {
                    old_high.checked_sub(most)
                } else {
                    Some(old_high)
                };
                let high = high.ok_or(Problem::Damaged)?;
                if slice.is_kept {
                    (self.before.high, self.before.low) = (high, low);
                }
                let top = high.checked_add(low).ok_or(Problem::Damaged)?;
                [Some(top), top.checked_add(slice.order[1])]
            }
            Order::Usual {
                for_others,
                for_bottom,
                cycle,
                ..
            } => {
                let mut place = match cycle.is_empty() {
                    true => 0,
                    false => turns + i64::from(slice.number),
                };
                if !slice.is_kept && place > 0 {
                    place -= 1;
                }
                let mut expected = 0;
                if place > 0 {
                    let len = cycle.len() as i64;
                    let sum = |cycle: &[i32]| cycle.iter().map(|it| i64::from(*it)).sum::<i64>();
                    let rest = ((place - 1) % len) as usize;
                    expected = (place - 1) / len * sum(cycle) + sum(&cycle[..=rest]);
                }
                if !slice.is_kept {
                    expected += i64::from(*for_others);
                }
                let top = expected + i64::from(slice.order[0]);
                let bottom = top + i64::from(*for_bottom) + i64::from(slice.order[1]);
                [i32::try_from(top).ok(), i32::try_from(bottom).ok()]
            }
            Order::None => {
                let time = 2 * (turns + i64::from(slice.number)) - i64::from(!slice.is_kept);
                [i32::try_from(time.max(0)).ok(); 2]
            }
        };
        match order {
            [Some(top), Some(bottom)] => Ok([top, bottom]),
            _ => Err(Problem::Damaged),
        }
    }

    /// The pictures that a slice refers to, as places in `kept`
    pub fn lists(&self, slice: &Slice, order: [i32; 2], film: &Film) -> [Vec<usize>; 2] {
        let now = order[0].min(order[1]);
        let all = || 0..self.kept.len();
        let mut marked: Vec<usize> = all().filter(|at| self.kept[*at].mark.is_some()).collect();
        marked.sort_by_key(|at| self.kept[*at].mark);
        let others = || all().filter(|at| self.kept[*at].mark.is_none());
        let mut lists = [Vec::new(), Vec::new()];
        match slice.kind {
            Kind::Inside => return lists,
            Kind::One => {
                lists[0] = others().collect();
                lists[0].sort_by_key(|at| Self::distance(&self.kept[*at], slice.number, film));
                lists[0].extend(&marked);
            }
            Kind::Both => {
                let time = |at: &usize| self.kept[*at].time();
                let mut earlier: Vec<usize> = others().filter(|at| time(at) < now).collect();
                let mut later: Vec<usize> = others().filter(|at| time(at) >= now).collect();
                earlier.sort_by_key(|at| std::cmp::Reverse(time(at)));
                later.sort_by_key(time);
                lists[0] = [&earlier[..], &later, &marked].concat();
                lists[1] = [&later[..], &earlier, &marked].concat();
                if lists[1].len() > 1 && lists[0] == lists[1] {
                    lists[1].swap(0, 1);
                }
            }
        }
        for (index, list) in lists.iter_mut().enumerate() {
            let len = slice.kept[index];
            list.truncate(len);
            self.arrange(list, len, &slice.moves[index], slice.number, film);
            // Something has to be there, also if the stream is damaged.
            let any = list.first().copied().unwrap_or(0);
            list.resize(len, any);
        }
        lists
    }

    fn arrange(&self, list: &mut Vec<usize>, len: usize, moves: &[Move], number: u32, film: &Film) {
        let most = 1_i64 << film.number_bits;
        let mut wanted = i64::from(number);
        for (to, step) in moves.iter().enumerate().take(len) {
            let found = match *step {
                Move::Marked(mark) => self.kept.iter().position(|it| it.mark == Some(mark)),
                Move::Down(by) | Move::Up(by) => {
                    let by = i64::from(by);
                    let is_up = matches!(step, Move::Up(_));
                    wanted = (wanted + if is_up { by } else { -by }).rem_euclid(most);
                    let is_it = |it: &Kept<P>| it.mark.is_none() && i64::from(it.number) == wanted;
                    self.kept.iter().position(is_it)
                }
            };
            let Some(found) = found else {
                continue;
            };
            // It comes to its new place, and goes away from those after that.
            list.insert(to.min(list.len()), found);
            let mut at = 0;
            list.retain(|it| {
                at += 1;
                at <= to + 1 || *it != found
            });
            list.truncate(len);
        }
    }

    /// Forgets the oldest picture if there is no room for another one.
    fn make_room(&mut self, number: u32, film: &Film) {
        while self.kept.len() >= film.most_kept.max(1) {
            let others = self.kept.iter().enumerate();
            let others = others.filter(|(_, it)| it.mark.is_none());
            let oldest = others.max_by_key(|(_, it)| Self::distance(it, number, film));
            // If all are marked, the stream is damaged.
            let at = oldest.map_or(0, |(at, _)| at);
            self.kept.remove(at);
        }
    }

    /// Keeps a picture, if others may refer to it. Returns when it is shown, which can have changed.
    pub fn end(&mut self, slice: &Slice, mut order: [i32; 2], picture: P, film: &Film) -> [i32; 2] {
        self.before.number = slice.number;
        self.before.has_forgotten = false;
        if !slice.is_kept {
            return order;
        }
        let mut number = slice.number;
        let mut mark = None;
        if slice.is_start {
            self.most_marked = slice.is_marked.then_some(0);
            mark = slice.is_marked.then_some(0);
        }
        for step in slice.keeping.iter().flatten() {
            let most = 1_i64 << film.number_bits;
            let find = |by: u32| (i64::from(slice.number) - i64::from(by)).rem_euclid(most);
            let is_it = |it: &Kept<P>, by| it.mark.is_none() && i64::from(it.number) == find(by);
            match *step {
                Keeping::Forget(by) => self.kept.retain(|it| !is_it(it, by)),
                Keeping::ForgetMarked(old) => self.kept.retain(|it| it.mark != Some(old)),
                Keeping::Mark(by, new) => {
                    self.kept.retain(|it| it.mark != Some(new));
                    if let Some(kept) = self.kept.iter_mut().find(|it| is_it(it, by)) {
                        kept.mark = Some(new);
                    }
                }
                Keeping::MostMarked(count) => {
                    self.most_marked = count.checked_sub(1);
                    self.kept
                        .retain(|it| it.mark.is_none_or(|mark| mark < count));
                }
                Keeping::ForgetAll => {
                    self.restart();
                    self.most_marked = None;
                    // This is the first picture for all after it.
                    let first = order[0].min(order[1]);
                    order = order.map(|it| it.saturating_sub(first));
                    number = 0;
                    self.before = Before {
                        low: order[0],
                        has_forgotten: true,
                        ..Before::default()
                    };
                }
                Keeping::MarkThis(new) => {
                    self.kept.retain(|it| it.mark != Some(new));
                    mark = Some(new);
                }
            }
        }
        self.make_room(number, film);
        self.before.kept_number = number;
        self.kept.push(Kept {
            picture,
            number,
            order,
            mark,
        });
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parameters::tests::{FILM, bytes};

    fn film(kept: usize) -> Film {
        let mut film = Film::read(&bytes(FILM)).unwrap().1;
        film.most_kept = kept;
        film
    }

    fn slice(kind: Kind, number: u32, order: i32) -> Slice {
        Slice {
            first: 0,
            kind,
            group: 0,
            number,
            is_start: false,
            is_kept: true,
            order: [order, 0],
            is_spatial: false,
            kept: if kind == Kind::Both { [4, 4] } else { [4, 0] },
            moves: [Vec::new(), Vec::new()],
            units: [0; 2],
            weights: None,
            keeping: None,
            is_marked: false,
            start_table: 0,
            quality: 26,
            edges: (0, [0; 2]),
            start: 0,
        }
    }

    /// Adds a picture that is called by its number.
    fn add(memory: &mut Memory<u32>, name: u32, slice: &Slice, film: &Film) -> [i32; 2] {
        let order = memory.begin(slice, film).unwrap();
        memory.end(slice, order, name, film);
        order
    }

    fn names(memory: &Memory<u32>, list: &[usize]) -> Vec<u32> {
        list.iter().map(|at| memory.kept[*at].picture).collect()
    }

    #[test]
    fn the_nearest_pictures_come_first() {
        let film = film(4);
        let mut memory = Memory::new();
        let start = Slice {
            is_start: true,
            ..slice(Kind::Inside, 0, 0)
        };
        add(&mut memory, 0, &start, &film);
        for (number, order) in [(1, 8), (2, 4), (3, 2)] {
            add(&mut memory, number, &slice(Kind::One, number, order), &film);
        }
        let one = slice(Kind::One, 4, 6);
        let order = memory.begin(&one, &film).unwrap();
        let [first, second] = memory.lists(&one, order, &film);
        assert_eq!(names(&memory, &first), [3, 2, 1, 0]);
        assert_eq!(second, []);
        let both = slice(Kind::Both, 4, 6);
        let [first, second] = memory.lists(&both, order, &film);
        assert_eq!(names(&memory, &first), [2, 3, 0, 1]);
        assert_eq!(names(&memory, &second), [1, 2, 3, 0]);
        // Without later ones, both lists would be the same.
        let [first, second] = memory.lists(&both, [20, 20], &film);
        assert_eq!(names(&memory, &first), [1, 2, 3, 0]);
        assert_eq!(names(&memory, &second), [2, 1, 3, 0]);

        let moved = Slice {
            kept: [3, 0],
            moves: [vec![Move::Down(3), Move::Up(2)], Vec::new()],
            ..one
        };
        let [first, _] = memory.lists(&moved, order, &film);
        assert_eq!(names(&memory, &first), [1, 3, 2]);
    }

    #[test]
    fn the_oldest_is_forgotten() {
        let film = film(2);
        let mut memory = Memory::new();
        // The numbers start again after 15.
        for name in 14..19 {
            let slice = slice(Kind::One, name % 16, name as i32 % 32 * 2);
            add(&mut memory, name, &slice, &film);
        }
        assert_eq!(names(&memory, &[0, 1]), [17, 18]);
        let next = slice(Kind::One, 3, 38);
        let [first, _] = memory.lists(&next, [38; 2], &film);
        assert_eq!(names(&memory, &first), [18, 17, 18, 18]);
    }

    #[test]
    fn the_stream_says_what_stays() {
        let film = film(4);
        let mut memory = Memory::new();
        for name in 0..3 {
            let slice = slice(Kind::One, name, name as i32 * 2);
            add(&mut memory, name, &slice, &film);
        }
        let keeping = Some(vec![
            Keeping::MostMarked(2),
            Keeping::Mark(3, 1),
            Keeping::Forget(1),
        ]);
        let next = Slice {
            keeping,
            ..slice(Kind::One, 3, 6)
        };
        add(&mut memory, 3, &next, &film);
        assert_eq!(names(&memory, &[0, 1, 2]), [0, 1, 3]);
        assert_eq!(memory.kept[0].mark, Some(1));
        let next = slice(Kind::One, 4, 8);
        let [first, _] = memory.lists(&next, [8; 2], &film);
        assert_eq!(names(&memory, &first), [3, 1, 0, 3]);
        let all = Slice {
            keeping: Some(vec![Keeping::ForgetAll]),
            ..slice(Kind::One, 4, 40)
        };
        add(&mut memory, 4, &all, &film);
        assert_eq!(memory.kept.len(), 1);
        assert_eq!((memory.kept[0].number, memory.kept[0].order), (0, [0, 0]));
        let order = add(&mut memory, 5, &slice(Kind::One, 1, 2), &film);
        assert_eq!(order, [2, 2]);
    }

    #[test]
    fn the_order_goes_on_after_the_last_bit() {
        let film = film(4);
        let mut memory = Memory::new();
        let orders = [0, 20, 40, 60, 16, 8, 36];
        let mut found = Vec::new();
        for (number, order) in orders.into_iter().enumerate() {
            found.push(
                add(
                    &mut memory,
                    0,
                    &slice(Kind::One, number as u32, order),
                    &film,
                )[0],
            );
        }
        assert_eq!(found, [0, 20, 40, 60, 80, 72, 100]);
    }

    #[test]
    fn missing_pictures_push_others_out() {
        let film = film(3);
        let mut memory = Memory::new();
        for name in 0..3 {
            let slice = slice(Kind::One, name, name as i32 * 2);
            add(&mut memory, name, &slice, &film);
        }
        memory.begin(&slice(Kind::One, 5, 10), &film).unwrap();
        let numbers: Vec<u32> = memory.kept.iter().map(|it| it.number).collect();
        assert_eq!(numbers, [2, 3, 4]);
        assert_eq!(names(&memory, &[0, 1, 2]), [2, 2, 2]);
    }

    #[test]
    fn a_damaged_stream_refers_to_something() {
        let film = film(4);
        let mut memory = Memory::<u32>::new();
        let wild = Slice {
            moves: [vec![Move::Marked(9), Move::Down(u32::MAX)], vec![]],
            ..slice(Kind::Both, 9, 0)
        };
        let order = memory.begin(&wild, &film).unwrap();
        assert_eq!(memory.lists(&wild, order, &film)[0], [0; 4]);
        memory.end(&wild, order, 1, &film);
        assert_eq!(memory.lists(&wild, order, &film)[1], [0; 4]);
    }
}
