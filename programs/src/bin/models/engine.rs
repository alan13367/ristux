//! The engine for models that are files on this computer. It only runs while somebody uses it,
//! because it needs as much memory as the model.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    net::TcpListener,
    path::Path,
    process::{Child, ChildStderr, Command, Stdio},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use ristux_programs::describe;

use crate::{
    config::{Api, Provider},
    service::{Answer, Refusal, models_of, refuse},
};

/// How the address of a provider begins that is a file.
pub const SCHEME: &str = "file:";
/// How much text and answer fit, if nobody says it.
pub const CONTEXT: u32 = 8192;
/// How long it stays after its last use. `MODELS_IDLE` in the unit is another number of seconds.
const IDLE: Duration = Duration::from_secs(600);
/// The longest wait until a model is loaded, or until others have finished with another one.
const PATIENCE: Duration = Duration::from_secs(600);

struct Engine {
    number: u64,
    /// The model that it was started for.
    model: Provider,
    /// Where it answers, with a key that only this service knows.
    here: Provider,
    child: Child,
    last_line: Arc<Mutex<String>>,
    users: usize,
    used: Instant,
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// At most one engine, because two would share the memory and the processors.
pub struct Engines {
    running: Mutex<Option<Engine>>,
    changed: Condvar,
    idle: Duration,
}

impl Default for Engines {
    fn default() -> Self {
        let idle = std::env::var("MODELS_IDLE").ok();
        let idle = idle.and_then(|text| text.parse().ok());
        Self {
            running: Mutex::default(),
            changed: Condvar::new(),
            idle: idle.map_or(IDLE, Duration::from_secs),
        }
    }
}

/// Keeps an engine running.
pub struct Use<'a> {
    engines: &'a Engines,
    number: u64,
    pub provider: Provider,
}

impl Drop for Use<'_> {
    fn drop(&mut self) {
        let mut running = self.engines.lock();
        if let Some(engine) = running.as_mut()
            && engine.number == self.number
        {
            engine.users -= 1;
            engine.used = Instant::now();
            self.engines.changed.notify_all();
        }
    }
}

/// The name of a model, from that of its file.
pub fn name_of(file: &str) -> String {
    let stem = Path::new(file).file_stem().unwrap_or_default();
    let usual = |char: char| if char.is_ascii_graphic() { char } else { '-' };
    stem.to_string_lossy().chars().map(usual).collect()
}

impl Engines {
    fn lock(&self) -> MutexGuard<'_, Option<Engine>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The engine for `model`, which is started if it does not run.
    pub fn get(&self, model: &Provider) -> Answer<Use<'_>> {
        let end = Instant::now() + PATIENCE;
        let mut running = self.lock();
        loop {
            let engine = running.as_mut();
            if engine.is_some_and(|engine| !matches!(engine.child.try_wait(), Ok(None))) {
                break;
            }
            match running.as_mut() {
                Some(engine) if engine.model.is_same_file(model) => {
                    engine.users += 1;
                    return Ok(self.used(engine));
                }
                Some(engine) if engine.users > 0 => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return refuse(503, "this computer is busy with another model");
                    }
                    let waited = self.changed.wait_timeout(running, left);
                    running = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
                _ => break,
            }
        }
        let number = running.as_ref().map_or(0, |engine| engine.number + 1);
        // The old one has to give its memory back first.
        *running = None;
        // Others wait at the lock, because they cannot do anything else either.
        let engine = running.insert(Engine::start(model, number)?);
        self.changed.notify_all();
        Ok(self.used(engine))
    }

    fn used(&self, engine: &Engine) -> Use<'_> {
        Use {
            engines: self,
            number: engine.number,
            provider: engine.here.clone(),
        }
    }

    /// Ends engines that nobody uses, for as long as the service runs.
    pub fn watch(&self) {
        let mut running = self.lock();
        loop {
            let left = match running.as_ref() {
                Some(engine) if engine.users == 0 => {
                    Some(self.idle.saturating_sub(engine.used.elapsed()))
                }
                _ => None,
            };
            running = match left {
                Some(Duration::ZERO) => {
                    *running = None;
                    continue;
                }
                Some(left) => {
                    let waited = self.changed.wait_timeout(running, left);
                    waited.unwrap_or_else(PoisonError::into_inner).0
                }
                None => {
                    let waited = self.changed.wait(running);
                    waited.unwrap_or_else(PoisonError::into_inner)
                }
            };
        }
    }

    /// Ends the engine of a model that is not wanted any more, unless somebody uses it. Then it
    /// ends like all others.
    pub fn forget(&self, model: &Provider) {
        let mut running = self.lock();
        if let Some(engine) = running.as_ref()
            && engine.users == 0
            && engine.model.is_same_file(model)
        {
            *running = None;
        }
    }
}

impl Engine {
    /// Starts nibble, and waits until it has loaded the model.
    fn start(model: &Provider, number: u64) -> Answer<Self> {
        let failed = |what: &str| {
            let what = what.to_owned();
            move |err: std::io::Error| Refusal(503, format!("{what}: {}", describe(&err)))
        };
        let file = model.file().unwrap_or_default();
        // It says this better than the engine, which cannot see that the file is there.
        File::open(file).map_err(|err| {
            Refusal(
                503,
                format!(
                    "{file}: {}; the user 'models' has to be able to read it, as in /srv",
                    describe(&err)
                ),
            )
        })?;
        let mut bytes = [0; 16];
        let random = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
        random.map_err(failed("/dev/urandom"))?;
        let key: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        // Somebody else could take the port meanwhile. Then the engine ends, and this fails.
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .map_err(failed("a port"))?
            .port();
        // What reads a file of strangers must not see the keys of other providers. It is not
        // urgent either: answers take all processors for a long time.
        let mut child = Command::new("/bin/nice")
            .args(["-n", "5", "/bin/sandbox", "run", "--net=all"])
            .args(["--env=NIBBLE_API_KEY", "--read", file, "--"])
            .args(["/bin/nibble", "serve", "--host", "127.0.0.1"])
            .args(["--port", &port.to_string(), "--model", file])
            .args(["--model-id", &name_of(file)])
            .args(["--ctx", &model.context.unwrap_or(CONTEXT).to_string()])
            .env("NIBBLE_API_KEY", &key)
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed("nibble"))?;
        let last_line = Arc::default();
        if let Some(output) = child.stderr.take() {
            let last_line = Arc::clone(&last_line);
            thread::spawn(move || pass_on(output, &last_line));
        }
        let mut engine = Self {
            number,
            model: model.clone(),
            here: Provider {
                address: format!("http://127.0.0.1:{port}/v1"),
                api: Api::OpenAi,
                key: Some(key),
                context: None,
            },
            child,
            last_line,
            users: 1,
            used: Instant::now(),
        };
        let end = Instant::now() + PATIENCE;
        loop {
            let is_there = models_of(&engine.here).is_ok();
            if !matches!(engine.child.try_wait(), Ok(None)) {
                // The reason can still be on its way.
                thread::sleep(Duration::from_millis(100));
                let line = engine.last_line.lock();
                let line = line.unwrap_or_else(PoisonError::into_inner).clone();
                return refuse(503, format!("the model does not start: {line}"));
            }
            if is_there {
                return Ok(engine);
            }
            if Instant::now() > end {
                return refuse(503, "the model takes too long to start");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Shows what the engine says in the journal, and keeps the last line for the user.
fn pass_on(output: ChildStderr, last_line: &Mutex<String>) {
    for line in BufReader::new(output).lines().map_while(Result::ok) {
        let line = line.trim();
        if !line.is_empty() {
            eprintln!("{line}");
            line.clone_into(&mut last_line.lock().unwrap_or_else(PoisonError::into_inner));
        }
    }
}
