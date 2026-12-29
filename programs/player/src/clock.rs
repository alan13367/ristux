//! Which moment of a file is heard now, for the pictures of a film.

use std::{
    io::Write,
    os::unix::net::UnixStream,
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// The sound card only says from time to time how far it is, and not to the microsecond. Small
/// differences are therefore only followed slowly, or pictures would come at uneven times.
const SMALL: f64 = 0.08;
const FOLLOWED: f64 = 0.05;
/// The sound does not wait longer than this for the first picture.
const PATIENCE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default)]
pub struct Now {
    /// In seconds
    pub position: f64,
    pub is_running: bool,
    /// How often it went on somewhere else
    pub jumps: u64,
}

#[derive(Default)]
struct Time {
    position: f64,
    since: Option<Instant>,
    jumps: u64,
    /// The first picture after a start or a jump is not there yet.
    is_early: bool,
    /// Who wants to know when it starts, stops, or jumps
    bell: Option<UnixStream>,
}

impl Time {
    fn at(&self, now: Instant) -> f64 {
        let passed = self.since.map(|it| now.saturating_duration_since(it));
        self.position + passed.unwrap_or_default().as_secs_f64()
    }

    fn hear(&mut self, position: f64, now: Instant) {
        let expected = self.at(now);
        let difference = position - expected;
        self.position = match self.since {
            Some(_) if difference.abs() < SMALL => expected + difference * FOLLOWED,
            _ => position,
        };
        if self.since.replace(now).is_none() {
            self.ring();
        }
    }

    fn stop(&mut self, position: f64) {
        (self.position, self.since) = (position, None);
        self.ring();
    }

    fn ring(&self) {
        if let Some(mut bell) = self.bell.as_ref() {
            // If it is full, it rings already.
            let _ = bell.write(&[1]);
        }
    }
}

#[derive(Default)]
pub struct Clock {
    time: Mutex<Time>,
    ready: Condvar,
}

impl Clock {
    fn time(&self) -> MutexGuard<'_, Time> {
        self.time.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn now(&self) -> Now {
        let time = self.time();
        Now {
            position: time.at(Instant::now()),
            is_running: time.since.is_some(),
            jumps: time.jumps,
        }
    }

    /// This is heard now.
    pub fn hear(&self, position: f64) {
        self.time().hear(position, Instant::now());
    }

    pub fn stop(&self, position: f64) {
        self.time().stop(position);
    }

    /// It goes on somewhere else as soon as something is heard.
    pub fn jump(&self, position: f64) {
        let mut time = self.time();
        time.jumps += 1;
        time.is_early = true;
        time.stop(position);
    }

    /// Another file starts.
    pub fn begin(&self) {
        let mut time = self.time();
        time.is_early = true;
        time.stop(0.0);
    }

    /// The first picture is there, or none will come.
    pub fn be_ready(&self) {
        self.time().is_early = false;
        self.ready.notify_all();
    }

    /// Waits until then, so that no picture comes too late.
    pub fn wait(&self) {
        let is_early = |time: &mut Time| time.is_early;
        let result = self
            .ready
            .wait_timeout_while(self.time(), PATIENCE, is_early);
        let (mut time, _) = result.unwrap_or_else(PoisonError::into_inner);
        time.is_early = false;
    }

    /// This hears when it starts, stops, or jumps.
    pub fn set_bell(&self, bell: UnixStream) {
        self.time().bell = Some(bell);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn small_differences_are_followed_slowly() {
        let start = Instant::now();
        let after = |millis| start + Duration::from_millis(millis);
        let mut time = Time::default();
        time.hear(5.0, start);
        assert!((time.at(after(100)) - 5.1).abs() < 1e-6);
        time.hear(5.12, after(100));
        assert!((time.at(after(100)) - 5.101).abs() < 1e-6);
        for step in 2..200 {
            time.hear(5.02 + step as f64 / 10.0, after(step * 100));
        }
        assert!((time.at(after(20_000)) - 25.02).abs() < 1e-3);
        time.hear(7.0, after(20_000));
        assert!((time.at(after(20_000)) - 7.0).abs() < 1e-6);
    }
}
