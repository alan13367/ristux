//! Where the pixels of a picture are: in memory of the program, in memory that a graphics card uses,
//! too, or somewhere that only the graphics card can read.

use std::{
    cell::RefCell,
    fmt,
    ops::{Deref, DerefMut},
    rc::Rc,
    sync::Arc,
};

/// Smaller pictures are not worth memory of their own on the graphics card.
const SMALLEST: usize = 64 * 64;

/// Memory that the processor and a graphics card use.
pub trait Memory: Send + Sync {
    fn words(&self) -> &[u32];
    fn words_mut(&mut self) -> &mut [u32];
    /// For the graphics card
    fn address(&self) -> u64;
}

/// A picture of another program that only the graphics card can read.
pub trait Foreign: Send + Sync {
    fn place(&self) -> Place;
}

/// How rows follow each other in memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Tiles {
    #[default]
    None,
    X,
    Y,
}

/// Where a graphics card finds a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub address: u64,
    /// Bytes from one row to the next
    pub row: u32,
    pub tiles: Tiles,
    /// Others use it, too, and may not look into the caches of the processor.
    pub is_shared: bool,
}

type Source = Rc<dyn Fn(usize) -> Option<Box<dyn Memory>>>;

thread_local! {
    static SOURCE: RefCell<Option<Source>> = const { RefCell::new(None) };
}

/// From now on, large pictures that this thread makes are in memory from there, as long as there is
/// some.
pub fn use_memory(source: Option<Source>) {
    SOURCE.set(source);
}

enum Storage {
    Own(Vec<u32>),
    Shared(Box<dyn Memory>, usize),
    Foreign(Arc<dyn Foreign>),
}

/// The pixels of a picture, row by row. Those of others look like none at all.
pub struct Pixels(Storage);

impl Pixels {
    /// So many transparent ones
    pub fn new(len: usize) -> Self {
        Self::shared(len).unwrap_or_else(|| Self(Storage::Own(vec![0; len])))
    }

    fn shared(len: usize) -> Option<Self> {
        if len < SMALLEST {
            return None;
        }
        let source = SOURCE.with_borrow(Clone::clone)?;
        let memory = source(len).filter(|memory| memory.words().len() >= len)?;
        Some(Self(Storage::Shared(memory, len)))
    }

    pub fn foreign(memory: Arc<dyn Foreign>) -> Self {
        Self(Storage::Foreign(memory))
    }

    pub fn is_foreign(&self) -> bool {
        matches!(self.0, Storage::Foreign(_))
    }

    /// Where the graphics card finds them, for a picture of this width.
    pub fn place(&self, width: i32) -> Option<Place> {
        match &self.0 {
            Storage::Own(_) => None,
            Storage::Shared(memory, _) => Some(Place {
                address: memory.address(),
                row: width as u32 * 4,
                tiles: Tiles::None,
                is_shared: false,
            }),
            Storage::Foreign(memory) => Some(memory.place()),
        }
    }
}

impl Deref for Pixels {
    type Target = [u32];

    fn deref(&self) -> &[u32] {
        match &self.0 {
            Storage::Own(pixels) => pixels,
            Storage::Shared(memory, len) => &memory.words()[..*len],
            Storage::Foreign(_) => &[],
        }
    }
}

impl DerefMut for Pixels {
    fn deref_mut(&mut self) -> &mut [u32] {
        match &mut self.0 {
            Storage::Own(pixels) => pixels,
            Storage::Shared(memory, len) => &mut memory.words_mut()[..*len],
            Storage::Foreign(_) => &mut [],
        }
    }
}

impl Clone for Pixels {
    fn clone(&self) -> Self {
        match &self.0 {
            Storage::Own(pixels) => Self(Storage::Own(pixels.clone())),
            Storage::Foreign(memory) => Self(Storage::Foreign(Arc::clone(memory))),
            Storage::Shared(..) => match Self::shared(self.len()) {
                Some(mut copy) => {
                    copy.copy_from_slice(self);
                    copy
                }
                None => Self(Storage::Own(self.to_vec())),
            },
        }
    }
}

impl Default for Pixels {
    fn default() -> Self {
        Self(Storage::Own(Vec::new()))
    }
}

impl From<Vec<u32>> for Pixels {
    fn from(pixels: Vec<u32>) -> Self {
        Self(Storage::Own(pixels))
    }
}

impl FromIterator<u32> for Pixels {
    fn from_iter<T: IntoIterator<Item = u32>>(pixels: T) -> Self {
        Vec::from_iter(pixels).into()
    }
}

impl<'a> IntoIterator for &'a Pixels {
    type Item = &'a u32;
    type IntoIter = std::slice::Iter<'a, u32>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for Pixels {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<const N: usize> PartialEq<[u32; N]> for Pixels {
    fn eq(&self, other: &[u32; N]) -> bool {
        **self == *other
    }
}

impl fmt::Debug for Pixels {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "{} pixels", self.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lent(Vec<u32>);

    impl Memory for Lent {
        fn words(&self) -> &[u32] {
            &self.0
        }

        fn words_mut(&mut self) -> &mut [u32] {
            &mut self.0
        }

        fn address(&self) -> u64 {
            4096
        }
    }

    #[test]
    fn large_pictures_are_where_the_graphics_card_finds_them() {
        let rest = Rc::new(RefCell::new(2));
        let count = Rc::clone(&rest);
        use_memory(Some(Rc::new(move |len| {
            let mut count = count.borrow_mut();
            *count = usize::checked_sub(*count, 1)?;
            Some(Box::new(Lent(vec![0; len + 100])))
        })));
        assert_eq!(Pixels::new(100).place(10), None);
        let mut large = Pixels::new(SMALLEST);
        assert_eq!(large.len(), SMALLEST);
        let place = large.place(64).unwrap();
        assert_eq!((place.address, place.row), (4096, 256));
        large[5] = 7;
        let copy = large.clone();
        assert!(copy.place(64).is_some() && copy[5] == 7);
        // There is no more memory, but there are still pictures.
        assert_eq!(*rest.borrow(), 0);
        let copy = large.clone();
        assert!(copy.place(64).is_none() && copy[5] == 7);
        assert!(Pixels::new(SMALLEST).place(64).is_none());
        use_memory(None);
    }
}
