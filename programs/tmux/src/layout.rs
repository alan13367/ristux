//! How the panes of a window share its place.

/// A pane has a number that is never used again.
pub type Pane = usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Area {
    pub row: usize,
    pub column: usize,
    pub rows: usize,
    pub columns: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Left,
    Right,
    Up,
    Down,
}

/// Panes next to each other, or one above the other, with a line between them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Node {
    Pane(Pane),
    Split {
        is_side_by_side: bool,
        /// Each with its columns or rows. They are adapted when the window changes.
        parts: Vec<(Node, usize)>,
    },
}

/// Shares a length in the same proportions as before. Everybody gets at least one.
fn fit(sizes: &[usize], length: usize) -> Vec<usize> {
    let room = length.saturating_sub(sizes.len() - 1).max(sizes.len());
    let before: usize = sizes.iter().sum::<usize>().max(1);
    if before == room {
        return sizes.to_vec();
    }
    let mut new: Vec<_> = sizes
        .iter()
        .map(|size| (size * room / before).max(1))
        .collect();
    // What was lost by rounding goes to the last ones, and what is too much comes from the largest.
    let mut at = new.len();
    while new.iter().sum::<usize>() < room {
        at = if at == 0 { new.len() - 1 } else { at - 1 };
        new[at] += 1;
    }
    while new.iter().sum::<usize>() > room {
        let Some(largest) = new.iter_mut().max() else {
            break;
        };
        *largest -= 1;
    }
    new
}

impl Node {
    /// Gives each pane its place, and adapts the sizes.
    pub fn place(&mut self, area: Area, found: &mut Vec<(Pane, Area)>) {
        match self {
            Self::Pane(pane) => found.push((*pane, area)),
            Self::Split {
                is_side_by_side,
                parts,
            } => {
                let sizes: Vec<_> = parts.iter().map(|(_, size)| *size).collect();
                let length = if *is_side_by_side {
                    area.columns
                } else {
                    area.rows
                };
                let mut at = 0;
                for ((node, size), new) in parts.iter_mut().zip(fit(&sizes, length)) {
                    *size = new;
                    let mut own = area;
                    if *is_side_by_side {
                        (own.column, own.columns) = (area.column + at, new);
                    } else {
                        (own.row, own.rows) = (area.row + at, new);
                    }
                    node.place(own, found);
                    at += new + 1;
                }
            }
        }
    }

    pub fn panes(&self) -> Vec<Pane> {
        match self {
            Self::Pane(pane) => vec![*pane],
            Self::Split { parts, .. } => parts.iter().flat_map(|(node, _)| node.panes()).collect(),
        }
    }

    /// Puts a new pane beside or below another one, or before it.
    pub fn split(
        &mut self,
        of: Pane,
        new: Pane,
        is_side_by_side: bool,
        is_before: bool,
        sizes: [usize; 2],
    ) {
        let [kept, given] = sizes;
        let mut pair = vec![(Self::Pane(of), kept), (Self::Pane(new), given)];
        if is_before {
            pair.reverse();
        }
        match self {
            Self::Pane(pane) if *pane == of => {
                *self = Self::Split {
                    is_side_by_side,
                    parts: pair,
                };
            }
            Self::Pane(_) => {}
            Self::Split {
                is_side_by_side: is_same,
                parts,
            } => {
                let here = parts.iter().position(|(node, _)| *node == Self::Pane(of));
                match here {
                    Some(at) if *is_same == is_side_by_side => drop(parts.splice(at..=at, pair)),
                    _ => {
                        for (node, _) in parts {
                            node.split(of, new, is_side_by_side, is_before, sizes);
                        }
                    }
                }
            }
        }
    }

    /// Lets two panes change places. The other one can be from somewhere else.
    pub fn swap(&mut self, one: Pane, other: Pane) {
        match self {
            Self::Pane(pane) if *pane == one => *pane = other,
            Self::Pane(pane) if *pane == other => *pane = one,
            Self::Pane(_) => {}
            Self::Split { parts, .. } => {
                parts.iter_mut().for_each(|(node, _)| node.swap(one, other));
            }
        }
    }

    /// One of the usual arrangements.
    pub fn arranged(name: &str, panes: &[Pane]) -> Option<Self> {
        let line = |is_side_by_side: bool, nodes: Vec<Self>| match <[Self; 1]>::try_from(nodes) {
            Ok([node]) => node,
            Err(nodes) => Self::Split {
                is_side_by_side,
                parts: nodes.into_iter().map(|node| (node, 100)).collect(),
            },
        };
        let all = |panes: &[Pane]| {
            panes
                .iter()
                .map(|pane| Self::Pane(*pane))
                .collect::<Vec<_>>()
        };
        let (first, rest) = panes.split_first()?;
        let with_main = |is_side_by_side: bool| match rest {
            [] => Self::Pane(*first),
            _ => line(
                is_side_by_side,
                vec![Self::Pane(*first), line(!is_side_by_side, all(rest))],
            ),
        };
        Some(match name {
            "even-horizontal" => line(true, all(panes)),
            "even-vertical" => line(false, all(panes)),
            "main-horizontal" => with_main(false),
            "main-vertical" => with_main(true),
            "tiled" => {
                let (mut rows, mut columns) = (1, 1);
                while rows * columns < panes.len() {
                    rows += 1;
                    if rows * columns < panes.len() {
                        columns += 1;
                    }
                }
                line(
                    false,
                    panes
                        .chunks(columns)
                        .map(|row| line(true, all(row)))
                        .collect(),
                )
            }
            _ => return None,
        })
    }

    /// The arrangement as text, in the way of tmux.
    pub fn describe(&self, area: Area) -> String {
        let text = self.describe_part(area);
        let sum = text.bytes().fold(0u16, |sum, byte| {
            sum.rotate_right(1).wrapping_add(byte.into())
        });
        format!("{sum:04x},{text}")
    }

    fn describe_part(&self, area: Area) -> String {
        let Area {
            row,
            column,
            rows,
            columns,
        } = area;
        let head = format!("{columns}x{rows},{column},{row}");
        let Self::Split {
            is_side_by_side,
            parts,
        } = self
        else {
            return format!("{head},{}", self.panes()[0]);
        };
        let mut at = 0;
        let inner = parts.iter().map(|(node, size)| {
            let mut own = area;
            if *is_side_by_side {
                (own.column, own.columns) = (column + at, *size);
            } else {
                (own.row, own.rows) = (row + at, *size);
            }
            at += size + 1;
            node.describe_part(own)
        });
        let inner = inner.collect::<Vec<_>>().join(",");
        let [open, close] = if *is_side_by_side {
            ['{', '}']
        } else {
            ['[', ']']
        };
        format!("{head}{open}{inner}{close}")
    }

    /// Takes a pane away, and gives its place to a neighbor. Returns whether nothing is left.
    pub fn remove(&mut self, pane: Pane) -> bool {
        let Self::Split { parts, .. } = self else {
            return *self == Self::Pane(pane);
        };
        let gone = parts.iter_mut().position(|(node, _)| node.remove(pane));
        if let Some(at) = gone {
            let (_, size) = parts.remove(at);
            let neighbor = at.saturating_sub(1);
            if let Some((_, own)) = parts.get_mut(neighbor) {
                *own += size + 1;
            }
        }
        match parts.len() {
            0 => true,
            1 => {
                if let Some((node, _)) = parts.pop() {
                    *self = node;
                }
                false
            }
            _ => false,
        }
    }

    /// Moves the line at a side of a pane. Returns whether there is one.
    pub fn resize(&mut self, pane: Pane, side: Side, by: usize) -> bool {
        let Self::Split {
            is_side_by_side,
            parts,
        } = self
        else {
            return false;
        };
        let Some(at) = parts
            .iter()
            .position(|(node, _)| node.panes().contains(&pane))
        else {
            return false;
        };
        // The line nearest to the pane is the one that moves.
        if parts[at].0.resize(pane, side, by) {
            return true;
        }
        let is_along = matches!(side, Side::Left | Side::Right) == *is_side_by_side;
        if !is_along || parts.len() < 2 {
            return false;
        }
        // The last one has its line at the other side.
        let line = at.min(parts.len() - 2);
        let is_forward = matches!(side, Side::Right | Side::Down);
        let (grows, shrinks) = if is_forward {
            (line, line + 1)
        } else {
            (line + 1, line)
        };
        let by = by.min(parts[shrinks].1 - 1);
        parts[shrinks].1 -= by;
        parts[grows].1 += by;
        true
    }
}

/// The pane at a side of another one. At the end, it goes on at the other end.
pub fn neighbor(places: &[(Pane, Area)], of: Pane, side: Side) -> Option<Pane> {
    let (_, own) = places.iter().find(|(pane, _)| *pane == of)?;
    let overlaps = |one: usize, len: usize, other: usize, other_len: usize| {
        one < other + other_len && other < one + len
    };
    let is_level = |area: &Area| match side {
        Side::Left | Side::Right => overlaps(own.row, own.rows, area.row, area.rows),
        _ => overlaps(own.column, own.columns, area.column, area.columns),
    };
    // How far one has to go in this direction, around the end if necessary.
    let distance = |area: &Area| {
        const AROUND: usize = 1 << 20;
        let (from, to) = match side {
            Side::Left => (area.column + area.columns, own.column),
            Side::Right => (own.column + own.columns, area.column),
            Side::Up => (area.row + area.rows, own.row),
            Side::Down => (own.row + own.rows, area.row),
        };
        if to >= from {
            to - from
        } else {
            AROUND + to - from
        }
    };
    let others = places
        .iter()
        .filter(|(pane, area)| *pane != of && is_level(area));
    others
        .min_by_key(|(_, area)| distance(area))
        .map(|(pane, _)| *pane)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Area = Area {
        row: 0,
        column: 0,
        rows: 24,
        columns: 80,
    };

    fn places(node: &mut Node) -> Vec<(Pane, [usize; 4])> {
        let mut found = Vec::new();
        node.place(ALL, &mut found);
        let numbers = |area: Area| [area.row, area.column, area.rows, area.columns];
        found
            .into_iter()
            .map(|(pane, area)| (pane, numbers(area)))
            .collect()
    }

    /// 1 at the left, and at the right 2 above 3.
    fn three() -> Node {
        let mut node = Node::Pane(1);
        node.split(1, 2, true, false, [40, 39]);
        node.split(2, 3, false, false, [12, 11]);
        node
    }

    #[test]
    fn panes_share_the_place() {
        let mut node = three();
        let expected = [
            (1, [0, 0, 24, 40]),
            (2, [0, 41, 12, 39]),
            (3, [13, 41, 11, 39]),
        ];
        assert_eq!(places(&mut node), expected);
        node.split(3, 4, false, true, [5, 5]);
        assert_eq!(node.panes(), [1, 2, 4, 3]);
        assert!(!node.remove(1));
        assert_eq!(places(&mut node)[0].1[3], 80);
        assert!(!node.remove(4) && !node.remove(2));
        assert_eq!(node, Node::Pane(3));
        assert!(node.remove(3));
    }

    #[test]
    fn arrangements() {
        let mut node = Node::arranged("tiled", &[1, 2, 3, 4, 5]).unwrap();
        let found = places(&mut node);
        assert_eq!(found.len(), 5);
        assert_eq!((found[1].1, found[4].1[3]), ([0, 40, 7, 40], 80));
        assert_eq!(Node::arranged("tiled", &[7]), Some(Node::Pane(7)));
        assert_eq!(Node::arranged("other", &[7]), None);
        node.swap(1, 9);
        assert_eq!(node.panes(), [9, 2, 3, 4, 5]);
        let mut node = Node::Pane(0);
        // This is what tmux says for a new window.
        assert_eq!(node.describe(ALL), "b25d,80x24,0,0,0");
        node.split(0, 1, false, false, [12, 11]);
        assert!(
            node.describe(ALL)
                .ends_with(",80x24,0,0[80x12,0,0,0,80x11,0,13,1]")
        );
    }

    #[test]
    fn sizes_fit() {
        assert_eq!(fit(&[40, 39], 80), [40, 39]);
        assert_eq!(fit(&[40, 39], 40), [19, 20]);
        assert_eq!(fit(&[1, 100], 6), [1, 4]);
        assert_eq!(fit(&[5, 5, 5], 2), [1, 1, 1]);
        for length in 5..200 {
            assert_eq!(fit(&[3, 9, 4], length).iter().sum::<usize>(), length - 2);
        }
    }

    #[test]
    fn lines_move() {
        let mut node = three();
        assert!(node.resize(1, Side::Right, 5));
        assert_eq!(places(&mut node)[0].1, [0, 0, 24, 45]);
        assert!(node.resize(3, Side::Up, 100));
        assert_eq!(places(&mut node)[1].1[2], 1);
        assert!(!node.resize(1, Side::Up, 1));
        assert!(node.resize(3, Side::Left, 45));
        assert_eq!(places(&mut node)[0].1[3], 1);
    }

    #[test]
    fn neighbors() {
        let mut found = Vec::new();
        three().place(ALL, &mut found);
        assert_eq!(neighbor(&found, 1, Side::Right), Some(2));
        assert_eq!(neighbor(&found, 3, Side::Left), Some(1));
        assert_eq!(neighbor(&found, 2, Side::Down), Some(3));
        assert_eq!(neighbor(&found, 3, Side::Down), Some(2));
        assert_eq!(neighbor(&found, 1, Side::Left), Some(2));
        assert_eq!(neighbor(&found, 1, Side::Up), None);
    }
}
