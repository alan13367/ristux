//! Which size the screen should have.
//!
//! A new one is only tried at first, because it can leave the user without a picture. The program
//! that offers sizes writes it down as `try`, and as `size` when the user has seen it and agrees.
//! Without that, the old one comes back after some time, whatever that program does. What was
//! tried before the desktop started never counts.

use std::time::{Duration, Instant};

use ristux_settings::{Desktop as Settings, ScreenSize};

/// A bit more than the settings say, so that they are the ones that go back.
const TRIAL: Duration = Duration::from_secs(20);

pub struct Sizes {
    /// The size at the start, for users who have not chosen one.
    first: ScreenSize,
    trial: Option<(ScreenSize, Instant)>,
    /// Nobody has agreed to this one in time.
    refused: Option<ScreenSize>,
    /// What was asked for last. It is not tried again if the screen could not do it.
    asked: ScreenSize,
}

impl Sizes {
    pub fn new(first: ScreenSize, settings: &Settings) -> Self {
        Self {
            first,
            trial: None,
            refused: settings.screen_trial,
            asked: first,
        }
    }

    /// Another size than the last time, if it is time for that.
    pub fn next(&mut self, settings: &Settings, now: Instant) -> Option<ScreenSize> {
        let wanted = self.wanted(settings, now);
        (std::mem::replace(&mut self.asked, wanted) != wanted).then_some(wanted)
    }

    fn wanted(&mut self, settings: &Settings, now: Instant) -> ScreenSize {
        let usual = settings.screen.unwrap_or(self.first);
        let Some(size) = settings.screen_trial else {
            self.trial = None;
            self.refused = None;
            return usual;
        };
        if self.refused == Some(size) {
            return usual;
        }
        let trial = self.trial.filter(|(tried, _)| *tried == size);
        let (_, end) = *self.trial.insert(trial.unwrap_or((size, now + TRIAL)));
        if now >= end {
            self.trial = None;
            self.refused = Some(size);
            return usual;
        }
        size
    }

    /// When it has to be looked at again.
    pub fn end(&self) -> Option<Instant> {
        self.trial.map(|(_, end)| end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_size_comes_back() {
        let size = |width| ScreenSize { width, height: 1000, rate: 60 };
        let settings = |usual: i32, trial: i32| Settings {
            screen: (usual > 0).then(|| size(usual)),
            screen_trial: (trial > 0).then(|| size(trial)),
            ..Settings::default()
        };
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut sizes = Sizes::new(size(1), &settings(0, 7));
        // What was tried before does not count.
        assert_eq!(sizes.next(&settings(0, 7), at(0)), None);
        assert_eq!(sizes.next(&settings(0, 2), at(1)), Some(size(2)));
        assert_eq!(sizes.next(&settings(0, 2), at(20)), None);
        assert_eq!(sizes.end(), Some(at(21)));
        assert_eq!(sizes.next(&settings(0, 2), at(21)), Some(size(1)));
        assert_eq!(sizes.end(), None);
        assert_eq!(sizes.next(&settings(0, 2), at(22)), None);
        // It can be tried again after the settings have taken it back.
        assert_eq!(sizes.next(&settings(0, 0), at(23)), None);
        assert_eq!(sizes.next(&settings(0, 2), at(24)), Some(size(2)));
        // Another one starts the time again.
        assert_eq!(sizes.next(&settings(0, 3), at(40)), Some(size(3)));
        assert_eq!(sizes.end(), Some(at(60)));
        // The user agrees.
        assert_eq!(sizes.next(&settings(3, 0), at(50)), None);
        assert_eq!(sizes.next(&settings(3, 0), at(500)), None);
        assert_eq!(sizes.next(&settings(0, 0), at(501)), Some(size(1)));
    }
}
