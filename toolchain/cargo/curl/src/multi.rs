//! Many requests at once. Each connection has a thread.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use ristux_http::url::Url;

use crate::{
    Error, MultiError,
    easy::{Easy2, Handler},
    transfer::Pool,
};

/// How many connections to one server replace one that carries many requests at once. Browsers
/// use as many.
const INSTEAD_OF_MULTIPLEXING: usize = 6;
/// When nobody says how long nothing can arrive.
const IDLE_TIME: Duration = Duration::from_secs(60);

type Job = Box<dyn FnOnce(&Pool) + Send>;

#[derive(Default)]
struct Server {
    waiting: VecDeque<Job>,
    threads: usize,
}

#[derive(Default)]
struct State {
    servers: HashMap<String, Server>,
    running: u32,
    done: Vec<Message>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Something is done.
    changed: Condvar,
    pool: Pool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

pub struct Multi {
    shared: Arc<Shared>,
    most: usize,
    is_multiplexing: bool,
}

struct Transfer<H> {
    token: Arc<AtomicUsize>,
    /// Whether it no longer counts, because it is done or nobody wants it. Only changes with the
    /// state locked.
    is_over: AtomicBool,
    easy: Mutex<Option<Easy2<H>>>,
}

pub struct Easy2Handle<H> {
    transfer: Arc<Transfer<H>>,
    shared: Arc<Shared>,
}

pub struct Message {
    token: Arc<AtomicUsize>,
    result: Result<(), Error>,
}

pub struct WaitFd(());

impl Multi {
    pub fn new() -> Self {
        Self {
            shared: Arc::default(),
            most: usize::MAX,
            is_multiplexing: false,
        }
    }

    pub fn pipelining(&mut self, _: bool, is_multiplexing: bool) -> Result<(), MultiError> {
        self.is_multiplexing = is_multiplexing;
        Ok(())
    }

    pub fn set_max_host_connections(&mut self, most: usize) -> Result<(), MultiError> {
        self.most = if most == 0 { usize::MAX } else { most };
        Ok(())
    }

    /// Starts a transfer, or puts it behind others to the same server.
    pub fn add2<H>(&self, mut easy: Easy2<H>) -> Result<Easy2Handle<H>, MultiError>
    where
        H: Handler + Send + 'static,
    {
        easy.request.idle_time.get_or_insert(IDLE_TIME);
        let place = Url::parse(&easy.request.url).map_or_else(|_| String::new(), |url| url.place());
        let transfer = Arc::new(Transfer {
            token: Arc::default(),
            is_over: AtomicBool::new(false),
            easy: Mutex::new(None),
        });
        let handle = Easy2Handle {
            transfer: transfer.clone(),
            shared: self.shared.clone(),
        };
        let shared = self.shared.clone();
        let job: Job = Box::new(move |pool| {
            if transfer.is_over.load(Ordering::Relaxed) {
                return;
            }
            let result = easy.perform_with(pool, &transfer.is_over);
            *transfer.easy.lock().unwrap() = Some(easy);
            let mut state = shared.lock();
            if !transfer.is_over.swap(true, Ordering::Relaxed) {
                state.running -= 1;
                let token = transfer.token.clone();
                state.done.push(Message { token, result });
                shared.changed.notify_all();
            }
        });

        let mut state = self.shared.lock();
        state.running += 1;
        let server = state.servers.entry(place.clone()).or_default();
        server.waiting.push_back(job);
        let most = match self.is_multiplexing {
            true => self.most.max(INSTEAD_OF_MULTIPLEXING),
            false => self.most,
        };
        if server.threads < most {
            server.threads += 1;
            let shared = self.shared.clone();
            thread::spawn(move || serve(&shared, &place));
        }
        Ok(handle)
    }

    /// Takes a transfer back that is done.
    pub fn remove2<H>(&self, handle: Easy2Handle<H>) -> Result<Easy2<H>, MultiError> {
        let easy = handle.transfer.easy.lock().unwrap().take();
        easy.ok_or_else(MultiError::new)
    }

    /// Says how many transfers are not done.
    pub fn perform(&self) -> Result<u32, MultiError> {
        Ok(self.shared.lock().running)
    }

    /// Tells about each transfer that was done since the last time.
    pub fn messages<F: FnMut(Message)>(&self, tell: F) {
        let done = std::mem::take(&mut self.shared.lock().done);
        done.into_iter().for_each(tell);
    }

    pub fn get_timeout(&self) -> Result<Option<Duration>, MultiError> {
        Ok(None)
    }

    pub fn wait(&self, _: &mut [WaitFd], time: Duration) -> Result<u32, MultiError> {
        let is_idle = |state: &mut State| state.done.is_empty() && state.running > 0;
        let waited = self
            .shared
            .changed
            .wait_timeout_while(self.shared.lock(), time, is_idle);
        Ok(waited.unwrap().0.done.len() as u32)
    }
}

impl Default for Multi {
    fn default() -> Self {
        Self::new()
    }
}

/// Does the work for one server until nothing is left.
fn serve(shared: &Shared, place: &str) {
    loop {
        let mut state = shared.lock();
        let Some(server) = state.servers.get_mut(place) else {
            return;
        };
        let Some(job) = server.waiting.pop_front() else {
            server.threads -= 1;
            if server.threads == 0 {
                state.servers.remove(place);
            }
            return;
        };
        drop(state);
        job(&shared.pool);
    }
}

impl<H> Easy2Handle<H> {
    pub fn set_token(&mut self, token: usize) -> Result<(), Error> {
        self.transfer.token.store(token, Ordering::Relaxed);
        Ok(())
    }
}

impl<H> Drop for Easy2Handle<H> {
    /// The thread stops soon, and nobody hears of it.
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        if !self.transfer.is_over.swap(true, Ordering::Relaxed) {
            state.running -= 1;
            self.shared.changed.notify_all();
        }
    }
}

impl Message {
    pub fn token(&self) -> Result<usize, Error> {
        Ok(self.token.load(Ordering::Relaxed))
    }

    pub fn result_for2<H>(&self, _: &Easy2Handle<H>) -> Option<Result<(), Error>> {
        Some(self.result.clone())
    }
}
