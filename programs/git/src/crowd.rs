//! Handing work to other threads, while this one gets the next.

use std::{
    io,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

/// As much is done alone before others start to help, which has to be worth it.
pub const ALONE: usize = 16;
/// What is larger is done at once, so that there is never much in memory.
pub const MOST_BYTES: usize = 256 << 10;
/// How many pieces go to another thread together, so that it does not have to wake up for each.
const TOGETHER: usize = 16;

/// Threads that do pieces of work of one kind, and give a result each when nothing more comes.
pub struct Crowd<P, R> {
    batch: Vec<P>,
    bytes: usize,
    send: SyncSender<Vec<P>>,
    threads: Vec<JoinHandle<R>>,
}

/// What comes to one of the threads.
pub struct Pieces<P>(Arc<Mutex<Receiver<Vec<P>>>>);

impl<P> Iterator for Pieces<P> {
    type Item = Vec<P>;

    fn next(&mut self) -> Option<Vec<P>> {
        self.0.lock().unwrap().recv().ok()
    }
}

impl<P: Send + 'static, R: Send + 'static> Crowd<P, R> {
    /// Each thread gets what `worker` makes for it, which has to take all pieces, also after an error.
    pub fn new<W>(worker: impl Fn() -> W) -> io::Result<Self>
    where
        W: FnOnce(Pieces<P>) -> R + Send + 'static,
    {
        // One of the CPUs is for this thread.
        let count = thread::available_parallelism().map_or(1, |count| count.get() - 1);
        let count = count.clamp(1, 8);
        let (send, receive) = sync_channel(count);
        let receive = Arc::new(Mutex::new(receive));
        let mut threads = Vec::new();
        for _ in 0..count {
            let (worker, pieces) = (worker(), Pieces(receive.clone()));
            threads.push(thread::Builder::new().spawn(move || worker(pieces))?);
        }
        Ok(Self {
            batch: Vec::new(),
            bytes: 0,
            send,
            threads,
        })
    }

    /// Waits when the others have enough to do.
    pub fn add(&mut self, piece: P, bytes: usize) {
        self.batch.push(piece);
        self.bytes += bytes;
        if self.batch.len() >= TOGETHER || self.bytes >= MOST_BYTES {
            self.send();
        }
    }

    fn send(&mut self) {
        self.bytes = 0;
        // Only fails if all threads have panicked, which `finish` finds.
        let _ = self.send.send(std::mem::take(&mut self.batch));
    }

    /// Waits until everything is done.
    pub fn finish(mut self) -> Vec<R> {
        self.send();
        drop(self.send);
        let threads = self.threads.into_iter();
        threads
            .map(|thread| thread.join().expect("a thread that helps"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_piece_is_done_once() {
        for count in [0, 1, 15, 16, 17, 5000] {
            let work = || |pieces: Pieces<usize>| pieces.flatten().collect::<Vec<_>>();
            let mut crowd = Crowd::new(work).unwrap();
            (0..count).for_each(|number| crowd.add(number, number * 100));
            let mut all = crowd.finish().concat();
            all.sort();
            assert!(all.into_iter().eq(0..count));
        }
    }
}
