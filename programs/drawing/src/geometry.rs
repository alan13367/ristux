//! Rectangles of pixels, and what has to be drawn again.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

impl std::ops::Add for Point {
    type Output = Self;

    /// Programs choose some of these numbers.
    fn add(self, other: Self) -> Self {
        Self::new(
            self.x.saturating_add(other.x),
            self.y.saturating_add(other.y),
        )
    }
}

impl std::ops::Sub for Point {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self::new(
            self.x.saturating_sub(other.x),
            self.y.saturating_sub(other.y),
        )
    }
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn at(place: Point, (width, height): (i32, i32)) -> Self {
        Self::new(place.x, place.y, width, height)
    }

    pub fn place(self) -> Point {
        Point::new(self.x, self.y)
    }

    pub fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    pub fn size(self) -> (i32, i32) {
        (self.width, self.height)
    }

    pub fn is_empty(self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub fn moved(self, by: Point) -> Self {
        Self::at(self.place() + by, (self.width, self.height))
    }

    pub fn contains(self, point: Point) -> bool {
        (self.x..self.right()).contains(&point.x) && (self.y..self.bottom()).contains(&point.y)
    }

    pub fn covers(self, other: Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let width = self.right().min(other.right()).saturating_sub(x);
        let height = self.bottom().min(other.bottom()).saturating_sub(y);
        let both = Self::new(x, y, width, height);
        (!both.is_empty()).then_some(both)
    }

    /// The smallest one around both.
    pub fn with(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let width = self.right().max(other.right()).saturating_sub(x);
        let height = self.bottom().max(other.bottom()).saturating_sub(y);
        Self::new(x, y, width, height)
    }

    pub fn pixels(self) -> i64 {
        i64::from(self.width) * i64::from(self.height)
    }

    /// Adds what is left of this one without `hole` to a list.
    fn cut(self, hole: Self, rest: &mut Vec<Self>) {
        let Some(hole) = self.intersection(hole) else {
            rest.push(self);
            return;
        };
        let parts = [
            Self::new(self.x, self.y, self.width, hole.y - self.y),
            Self::new(
                self.x,
                hole.bottom(),
                self.width,
                self.bottom() - hole.bottom(),
            ),
            Self::new(self.x, hole.y, hole.x - self.x, hole.height),
            Self::new(
                hole.right(),
                hole.y,
                self.right() - hole.right(),
                hole.height,
            ),
        ];
        rest.extend(parts.into_iter().filter(|part| !part.is_empty()));
    }
}

/// Areas that do not overlap, so that nothing is drawn twice.
#[derive(Clone, Debug, Default)]
pub struct Region(Vec<Rect>);

impl Region {
    /// More parts than this cost more than they save.
    const MOST: usize = 24;

    pub fn add(&mut self, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        self.remove(rect);
        self.0.push(rect);
        if self.0.len() > Self::MOST {
            let all = self.0.iter().copied().reduce(Rect::with);
            self.0 = all.into_iter().collect();
        }
    }

    pub fn remove(&mut self, hole: Rect) {
        let mut rest = Vec::with_capacity(self.0.len());
        for part in &self.0 {
            part.cut(hole, &mut rest);
        }
        self.0 = rest;
    }

    pub fn clip(&mut self, area: Rect) {
        self.0 = self
            .0
            .iter()
            .filter_map(|part| part.intersection(area))
            .collect();
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn rects(&self) -> &[Rect] {
        &self.0
    }

    pub fn contains(&self, point: Point) -> bool {
        self.0.iter().any(|part| part.contains(point))
    }

    pub fn pixels(&self) -> i64 {
        self.0.iter().map(|part| part.pixels()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_never_overlap() {
        let mut region = Region::default();
        region.add(Rect::new(0, 0, 10, 10));
        region.add(Rect::new(5, 5, 10, 10));
        assert_eq!(region.pixels(), 175);
        region.remove(Rect::new(0, 0, 100, 6));
        assert_eq!(region.pixels(), 4 * 10 + 4 * 5 + 5 * 10);
        assert!(region.contains(Point::new(14, 14)) && !region.contains(Point::new(0, 0)));
        region.clip(Rect::new(0, 0, 1, 1));
        assert!(region.is_empty());
    }

    #[test]
    fn many_parts_become_one() {
        let mut region = Region::default();
        (0..50).for_each(|at| region.add(Rect::new(at * 4, at * 4, 2, 2)));
        assert!(region.rects().len() <= Region::MOST);
        assert!((0..50).all(|at| region.contains(Point::new(at * 4, at * 4))));
    }

    #[test]
    fn huge_numbers_do_not_wrap() {
        let huge = Rect::new(i32::MAX - 1, i32::MIN, i32::MAX, i32::MAX);
        assert!(huge.intersection(Rect::new(0, 0, 100, 100)).is_none());
        assert_eq!(huge.moved(Point::new(9, -9)).x, i32::MAX);
    }
}
