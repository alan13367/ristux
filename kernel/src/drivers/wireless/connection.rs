//! The network that the computer has joined, and the card that other programs see.

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec::Vec};

use ristux_wireless::{
    data::{History, LOGIN, Packet},
    frame::Address,
    intel::{
        Command,
        join::{self, Key, Target},
        message::Received,
    },
};

use super::{intel::Radio, queue::Queue};
use crate::{
    net::{self, Card, EthernetFrame, MacAddr},
    sync::spinlock::SpinLock,
};

/// More packets than that wait only if the network has no time for them.
const MOST_WAITING: usize = 512;
/// How long the chip stays on the channel while somebody logs in, in units of 1.024 ms.
const LOGIN_TIME: u32 = 900;

const NO_MEMORY: &str = "there is not enough memory";

type Outcome<T> = Result<T, &'static str>;

pub struct Connection {
    target: Target,
    shared: Arc<Shared>,
    history: History,
    is_protected: bool,
    /// The name of the card, if programs can use the network.
    card: Option<String>,
}

struct Shared {
    own: Address,
    queue: SpinLock<Queue>,
    received: SpinLock<VecDeque<EthernetFrame>>,
}

/// What the network knows about it.
struct Station(Arc<Shared>);

impl Connection {
    /// Prepares the chip for a network. Nothing is sent yet.
    pub fn new(radio: &mut Radio, target: Target) -> Outcome<Self> {
        const FIRST: usize = 1;
        if !radio.channels.contains(&target.channel) {
            return Err("the channel is not allowed here");
        }
        let queue = Queue::new(radio.chip(), target.channel, target.address).ok_or(NO_MEMORY)?;
        let (entries, lengths) = queue.places();
        let connection = Self {
            shared: Arc::new(Shared {
                own: radio.address,
                queue: SpinLock::new(queue),
                received: SpinLock::new(VecDeque::new()),
            }),
            target,
            history: History::default(),
            is_protected: false,
            card: None,
        };
        // It counts from 0, and what was there before is gone.
        match connection.prepare(radio, entries, lengths) {
            Ok(number) if usize::from(number) >= FIRST => {
                connection.shared.queue.lock().open(number);
                Ok(connection)
            }
            result => {
                connection.leave(radio);
                Err(result.err().unwrap_or("the chip has no queue for frames"))
            }
        }
    }

    fn prepare(&self, radio: &mut Radio, entries: u64, lengths: u64) -> Outcome<u16> {
        let (own, target) = (radio.address, &self.target);
        let refused = "the chip refuses the network";
        radio.send(Command::use_channel(target.channel, true))?;
        radio.send(Command::choose_receivers(radio.antennas().1))?;
        radio.send(Command::add_network(own, target))?;
        let answer = radio.send(Command::connect_channel())?;
        if answer.get(..4) != Some(&[0; 4]) {
            return Err(refused);
        }
        let answer = radio.send(Command::add_access_point(target))?;
        if !join::is_added(&answer) {
            return Err(refused);
        }
        let answer = radio.send(Command::add_queue(entries, lengths))?;
        let number = join::queue_number(&answer).ok_or(refused)?;
        radio.send(Command::stay_on_channel(LOGIN_TIME))?;
        Ok(number)
    }

    /// The access point has accepted this computer.
    pub fn join(&mut self, radio: &mut Radio, number: u16, is_protected: bool) -> Outcome<()> {
        self.target.number = Some(number);
        self.is_protected = is_protected;
        radio.send(Command::change_access_point(&self.target))?;
        radio.send(Command::change_network(radio.address, &self.target))?;
        radio.send(Command::receive_all_the_time())?;
        radio.send(Command::receive_groups(&self.target))?;
        radio.send(Command::keep_alive(&self.target))?;
        radio.send(Command::choose_rates(self.target.channel))?;
        Ok(())
    }

    pub fn use_key(&mut self, radio: &mut Radio, key: &Key) -> Outcome<()> {
        if !join::is_added(&radio.send(Command::use_key(key))?) {
            return Err("the chip refuses the key");
        }
        self.history.forget_key(key.index);
        if !key.is_group {
            self.shared.queue.lock().encrypt();
        }
        Ok(())
    }

    /// Lets the other programs use it.
    pub fn open(&mut self) {
        if self.card.is_none() {
            self.card = Some(net::add_card(Box::new(Station(self.shared.clone()))));
        }
    }

    pub fn send_frame(&mut self, frame: Vec<u8>) -> Outcome<()> {
        let is_sent = self.shared.queue.lock().send_frame(frame);
        is_sent.then_some(()).ok_or("too many frames wait")
    }

    pub fn send_login(&mut self, contents: Vec<u8>) -> Outcome<()> {
        let packet = Packet {
            to: self.target.address,
            from: self.shared.own,
            kind: LOGIN,
            contents,
        };
        let is_sent = self.shared.queue.lock().send_packet(&packet);
        is_sent.then_some(()).ok_or("too many frames wait")
    }

    /// Takes a frame with data. Returns a part of the login, which is for the program.
    pub fn receive(&mut self, received: &Received) -> Option<Vec<u8>> {
        let packet = self.history.packet(
            &received.frame,
            self.shared.own,
            self.target.address,
            received.was_decrypted(),
            self.is_protected,
        )?;
        if packet.kind == LOGIN {
            return Some(packet.contents);
        }
        self.card.as_ref()?;
        let frame = EthernetFrame {
            dst: MacAddr(packet.to),
            src: MacAddr(packet.from),
            ethertype: packet.kind,
            payload: packet.contents,
        };
        let is_new = {
            let mut waiting = self.shared.received.lock();
            let has_room = waiting.len() < MOST_WAITING;
            let is_first = waiting.is_empty();
            if has_room {
                waiting.push_back(frame);
            }
            is_first
        };
        if is_new {
            net::wake();
        }
        None
    }

    /// The chip has sent everything in a queue up to here.
    pub fn finish(&mut self, queue: u8, up_to: usize) {
        let has_room = {
            let mut own = self.shared.queue.lock();
            own.number() == queue.into() && own.finish(up_to)
        };
        if has_room {
            net::wake();
        }
    }

    pub fn is_from(&self, address: &[u8]) -> bool {
        address == self.target.address
    }

    /// Takes everything back, as far as it was there. The chip does not read the queue afterwards.
    pub fn leave(mut self, radio: &mut Radio) {
        if let Some(name) = self.card.take() {
            net::remove_card(&name);
        }
        let (number, waiting) = {
            let mut queue = self.shared.queue.lock();
            (queue.number(), queue.close())
        };
        if radio.failure().is_some() {
            return;
        }
        // The firmware crashes when the queue goes away with frames, and the last one says goodbye.
        const SENDING_MS: u64 = 200;
        if let Some(end) = waiting
            && !radio.wait_until_sent(number, end, SENDING_MS)
        {
            let _ = radio.send(Command::forget_frames());
            radio.wait_until_sent(number, end, SENDING_MS);
        }
        let mut commands = Vec::new();
        if number != 0 {
            commands.extend([Command::end_stay(), Command::remove_queue()]);
        }
        commands.push(Command::remove_access_point());
        commands.push(Command::disconnect_channel());
        commands.push(Command::remove_network(self.shared.own, &self.target));
        commands.push(Command::leave_channel(self.target.channel));
        for command in commands {
            // What was never added cannot be removed, and that is fine.
            let _ = radio.send(command);
        }
        radio.forget_sent();
    }
}

impl Card for Station {
    fn mac(&self) -> MacAddr {
        MacAddr(self.0.own)
    }

    fn has_link(&self) -> bool {
        self.0.queue.lock().number() != 0
    }

    fn is_wireless(&self) -> bool {
        true
    }

    fn transmit(&mut self, frame: &EthernetFrame) -> bool {
        let packet = Packet {
            to: frame.dst.0,
            from: frame.src.0,
            kind: frame.ethertype,
            contents: frame.payload.clone(),
        };
        self.0.queue.lock().send_packet(&packet)
    }

    fn receive(&mut self) -> Option<EthernetFrame> {
        self.0.received.lock().pop_front()
    }

    /// The thread of the radio wakes the network.
    fn has_interrupts(&self) -> bool {
        true
    }

    fn listen(&mut self, _is_wanted: bool) -> bool {
        !self.0.received.lock().is_empty()
    }
}
