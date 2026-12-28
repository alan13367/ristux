//! Networks without a cable (Wi-Fi). `/dev/wifi` lets one program use the radio, with the messages
//! of `ristux_wireless::control`. The radio is off until a program asks for it, and when it closes
//! the file.
//!
//! One thread has the chip. It moves frames, and the program decides which network to join.

mod chip;
mod connection;
mod intel;
mod queue;
mod standin;

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec::Vec};

use ristux_wireless::{
    control::{self, Event as News, Request},
    frame::header_len,
    intel::{join::Target, message},
};

use self::{chip::Chip, connection::Connection, intel::Radio};
use crate::{
    drivers::pci::{self, PciDevice},
    fs::{FsResult, PollReady, VfsError, special::new_id},
    println,
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time::uptime_nanos,
};

/// More than that wait only if the program does not read them.
const MOST_EVENTS: usize = 1024;
const MOST_REQUESTS: usize = 64;

static SHARED: SpinLock<Shared> = SpinLock::new(Shared {
    owner: None,
    requests: VecDeque::new(),
    events: VecDeque::new(),
});

struct Shared {
    /// The open file. There can be only one.
    owner: Option<usize>,
    requests: VecDeque<Request>,
    events: VecDeque<Vec<u8>>,
}

/// `/dev/wifi`, opened by a program.
pub struct Control {
    pub id: usize,
}

fn find() -> Option<PciDevice> {
    let mut devices = pci::scan_all().into_iter();
    if standin::is_wanted() {
        // Any device will do, because the stand-in does not use it.
        return devices.next();
    }
    devices.find(|it| it.vendor_id == intel::VENDOR && intel::DEVICES.contains(&it.device_id))
}

/// Whether the computer has a radio that the driver knows.
pub fn is_there() -> bool {
    find().is_some()
}

/// Starts the thread for the radio, if there is one.
pub fn start() {
    if is_there() && !sched::start_server(serve) {
        println!("wifi: no memory for the thread");
    }
}

pub fn open() -> FsResult<Arc<Control>> {
    let id = new_id();
    let mut shared = SHARED.lock();
    if shared.owner.is_some() {
        return Err(VfsError::Busy);
    }
    shared.owner = Some(id);
    shared.requests.clear();
    shared.events.clear();
    Ok(Arc::new(Control { id }))
}

impl Control {
    /// One event.
    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        let mut shared = SHARED.lock();
        let event = shared.events.front().ok_or(VfsError::WouldBlock)?;
        let output = output.get_mut(..event.len()).ok_or(VfsError::Invalid)?;
        output.copy_from_slice(event);
        let event = shared.events.pop_front();
        drop(shared);
        Ok(event.map_or(0, |event| event.len()))
    }

    /// One request.
    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        if input.len() > control::LONGEST {
            return Err(VfsError::Invalid);
        }
        let request = Request::parse(input).ok_or(VfsError::Invalid)?;
        {
            let mut shared = SHARED.lock();
            if shared.requests.len() >= MOST_REQUESTS {
                return Err(VfsError::WouldBlock);
            }
            shared.requests.push_back(request);
        }
        sched::notify(Event::Wireless);
        Ok(input.len())
    }

    pub fn poll(&self) -> PollReady {
        let shared = SHARED.lock();
        PollReady {
            read: !shared.events.is_empty(),
            write: shared.requests.len() < MOST_REQUESTS,
            ..PollReady::default()
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let old = {
            let mut shared = SHARED.lock();
            shared.owner = None;
            (
                core::mem::take(&mut shared.requests),
                core::mem::take(&mut shared.events),
            )
        };
        drop(old);
        sched::notify(Event::Wireless);
    }
}

/// What the thread has.
struct Server {
    device: PciDevice,
    chip: Option<Chip>,
    /// For whom it works.
    owner: Option<usize>,
    radio: Option<Box<Radio>>,
    connection: Option<Connection>,
    is_searching: bool,
}

extern "C" fn serve(_: usize) {
    if let Some(device) = find() {
        let mut server = Server {
            device,
            chip: None,
            owner: None,
            radio: None,
            connection: None,
            is_searching: false,
        };
        server.run();
    }
    loop {
        sched::pause(u64::MAX / 2);
    }
}

impl Server {
    fn run(&mut self) {
        loop {
            let changes = sched::changes(Event::Wireless);
            let (owner, request) = {
                let mut shared = SHARED.lock();
                (shared.owner, shared.requests.pop_front())
            };
            if owner != self.owner {
                self.stop();
                self.owner = owner;
            }
            let had_request = request.is_some();
            if let Some(request) = request {
                let answer = match self.answer(request) {
                    Ok(()) => News::Done,
                    Err(reason) => News::Failed(reason.into()),
                };
                self.tell(&answer);
            }
            self.look();
            if had_request {
                continue;
            }
            // Looks now and then, in case an interrupt gets lost.
            const LONGEST: u64 = 100_000_000;
            let until = self.radio.is_some().then(|| uptime_nanos() + LONGEST);
            let _ = sched::wait_without_signals(&[Event::Wireless], until, || {
                (sched::changes(Event::Wireless) != changes).then_some(())
            });
        }
    }

    fn answer(&mut self, request: Request) -> Result<(), &'static str> {
        if request == Request::Start {
            return self.start();
        }
        let Some(radio) = &mut self.radio else {
            return match request {
                Request::Stop | Request::Leave => Ok(()),
                _ => Err("the radio is off"),
            };
        };
        match (request, &mut self.connection) {
            (Request::Stop, _) => self.stop(),
            (Request::Search { name }, _) => {
                if self.is_searching {
                    return Err("it is searching already");
                }
                radio.search(name.as_deref())?;
                self.is_searching = true;
            }
            (Request::Leave, connection) => {
                if let Some(connection) = connection.take() {
                    connection.leave(radio);
                }
            }
            (
                Request::Connect {
                    address,
                    channel,
                    interval,
                    period,
                },
                connection,
            ) => {
                if self.is_searching {
                    radio.end_search()?;
                    self.is_searching = false;
                }
                if let Some(old) = connection.take() {
                    old.leave(radio);
                }
                let target = Target {
                    address,
                    channel,
                    interval,
                    period,
                    number: None,
                };
                *connection = Some(Connection::new(radio, target)?);
            }
            (_, None) => return Err("there is no network"),
            (
                Request::Joined {
                    number,
                    is_protected,
                },
                Some(it),
            ) => it.join(radio, number, is_protected)?,
            (Request::UseKey(key), Some(it)) => it.use_key(radio, &key)?,
            (Request::Open, Some(it)) => it.open(),
            (Request::Send { frame }, Some(it)) => it.send_frame(frame)?,
            (Request::SendLogin { contents }, Some(it)) => it.send_login(contents)?,
            (Request::Start, _) => {}
        }
        Ok(())
    }

    fn start(&mut self) -> Result<(), &'static str> {
        if self.radio.is_none() {
            let chip = match self.chip {
                Some(chip) => chip,
                None if standin::is_wanted() => {
                    *self.chip.insert(standin::chip().ok_or("there is not enough memory")?)
                }
                None => *self.chip.insert(intel::look(&self.device)?),
            };
            if !chip.is_radio_allowed() {
                return Err("a switch has turned the radio off");
            }
            let file = match standin::is_wanted() {
                true => standin::firmware(),
                false => crate::fs::vfs::read_file(intel::FIRMWARE)
                    .map_err(|_| "the firmware is not installed")?,
            };
            self.radio = Some(Radio::start(self.device, chip, &file)?);
        }
        if let Some(radio) = &self.radio {
            self.tell(&News::Started {
                address: radio.address,
                country: radio.country,
                channels: radio.channels.clone(),
            });
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.is_searching = false;
        if let (Some(radio), Some(connection)) = (&mut self.radio, self.connection.take()) {
            connection.leave(radio);
        }
        // This turns it off.
        self.radio = None;
    }

    /// Passes on what the radio has.
    fn look(&mut self) {
        while let Some(message) = self.radio.as_mut().and_then(|radio| radio.take_message()) {
            const MISSED_BEACONS: (u8, u8) = (0, 0xa2);
            if message.is_search_end() {
                if core::mem::take(&mut self.is_searching) {
                    self.tell(&News::SearchEnd);
                }
                continue;
            }
            match (message.group, message.code) {
                _ if message.is_about_sending() => {
                    if let Some(connection) = &mut self.connection
                        && let Some(up_to) = message::sent_up_to(&message.data)
                    {
                        connection.finish(message.queue, up_to);
                    }
                }
                MISSED_BEACONS => {
                    if let Some(beacons) = message::missed_beacons(&message.data) {
                        self.tell(&News::Silence { beacons });
                    }
                }
                _ => {
                    if let Some(received) = message.frame() {
                        self.receive(received);
                    }
                }
            }
        }
        if let Some(failure) = self.radio.as_ref().and_then(|radio| radio.failure()) {
            println!("wifi: {}", failure);
            self.stop();
            self.tell(&News::Stopped(String::from(failure)));
        }
    }

    fn receive(&mut self, received: message::Received) {
        const KIND: u8 = 0b1100;
        const MANAGEMENT: u8 = 0b0000;
        const DATA: u8 = 0b1000;
        const SENDER: core::ops::Range<usize> = 10..16;
        const BEACON: u8 = ristux_wireless::frame::BEACON;

        let frame = &received.frame;
        if header_len(frame).is_none_or(|len| len > frame.len()) {
            return;
        }
        match frame[0] & KIND {
            DATA => {
                let connection = self.connection.as_mut();
                if let Some(contents) = connection.and_then(|it| it.receive(&received)) {
                    self.tell(&News::Login { contents });
                }
            }
            MANAGEMENT => {
                // Only a search is about others, and beacons are of no use without one.
                let is_own = self.connection.as_ref().is_some_and(|it| it.is_from(&frame[SENDER]));
                if self.is_searching || (is_own && frame[0] != BEACON) {
                    self.tell(&News::Frame {
                        channel: received.channel,
                        signal: received.signal,
                        bytes: received.frame,
                    });
                }
            }
            _ => {}
        }
    }

    fn tell(&self, event: &News) {
        let bytes = event.to_bytes();
        // Answers are never lost, or the program would wait for them.
        let can_be_lost = matches!(event, News::Frame { .. } | News::Silence { .. });
        let owner = {
            let mut shared = SHARED.lock();
            let is_full = shared.events.len() >= MOST_EVENTS && can_be_lost;
            if shared.owner != self.owner || is_full || bytes.len() > control::LONGEST {
                None
            } else {
                shared.events.push_back(bytes);
                shared.owner
            }
        };
        if let Some(owner) = owner {
            sched::notify(Event::Special(owner));
        }
    }
}
