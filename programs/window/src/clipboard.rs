//! What goes from one program to another: text that the user has copied or marked, and things that
//! are pulled with the mouse.
//!
//! The text goes through a pipe, and the other program may be slow, or this one itself. So nothing
//! here waits for it.

use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1 as Manager,
    zwp_primary_selection_device_v1::{self as primary_device, ZwpPrimarySelectionDeviceV1},
    zwp_primary_selection_offer_v1::{self as primary_offer, ZwpPrimarySelectionOfferV1},
    zwp_primary_selection_source_v1::{self as primary_source, ZwpPrimarySelectionSourceV1},
};

use crate::{Event, State, files, system};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selection {
    /// What the user has copied.
    Clipboard,
    /// What is marked, for the middle button of the mouse.
    Primary,
}

/// What a program would do with the things that the user pulls over it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wish {
    Nothing,
    Copy,
    /// It would move them, or copy them if the user wants that.
    Move,
}

#[derive(Clone, Debug)]
pub enum Things {
    Files(Vec<PathBuf>),
    Text(String),
}

/// What the user has let go above the window.
#[derive(Clone, Debug)]
pub struct Dropped {
    pub place: (f64, f64),
    pub things: Things,
    /// They should not stay where they were.
    pub is_move: bool,
}

/// The name for files.
const FILES: &str = "text/uri-list";
/// The names for text, the best one first.
const TEXT: [&str; 4] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
];
const PNG: &str = "image/png";
/// More does not get pasted.
const MOST: usize = 16 << 20;

/// The kinds of an offer.
#[derive(Default)]
pub struct Kinds(Mutex<Vec<String>>);

impl Kinds {
    fn add(&self, kind: String) {
        if let Ok(mut kinds) = self.0.lock() {
            kinds.push(kind);
        }
    }

    fn has_files(&self) -> bool {
        let kinds = self.0.lock();
        kinds.is_ok_and(|kinds| kinds.iter().any(|kind| kind == FILES))
    }

    /// The best one for things that were pulled.
    fn things(&self) -> Option<&'static str> {
        let files = self.has_files().then_some(FILES);
        files.or_else(|| self.text())
    }

    fn text(&self) -> Option<&'static str> {
        let kinds = self.0.lock().ok()?;
        TEXT.into_iter()
            .find(|text| kinds.iter().any(|kind| kind.eq_ignore_ascii_case(text)))
    }
}

/// Files that are pulled out of a window, for programs that know files, and for others.
pub struct Files {
    addresses: Arc<str>,
    lines: Arc<str>,
}

/// A picture that was copied, as a file.
pub struct Png(Arc<[u8]>);

/// Something above this window.
struct Above {
    offer: WlDataOffer,
    serial: u32,
    place: (f64, f64),
    /// What was said last.
    wish: Option<Wish>,
    action: DndAction,
}

/// What was let go, until all of it has come.
struct Coming {
    offer: WlDataOffer,
    place: (f64, f64),
    is_move: bool,
    are_files: bool,
}

impl Coming {
    fn end(self, bytes: &[u8]) -> Event {
        // Only now may the other program forget them.
        self.offer.finish();
        self.offer.destroy();
        let text = String::from_utf8_lossy(bytes);
        let things = match self.are_files {
            true => Things::Files(files::from_addresses(&text)),
            false => Things::Text(text.into_owned()),
        };
        Event::Dropped(Dropped {
            place: self.place,
            things,
            is_move: self.is_move,
        })
    }
}

enum Transfer {
    Receive(File, Vec<u8>, Option<Coming>),
    /// With how much has been sent.
    Send(File, Arc<[u8]>, usize),
}

impl Transfer {
    /// Goes on, and returns whether that was all.
    fn go_on(&mut self) -> bool {
        loop {
            let result = match self {
                Self::Receive(file, text, _) => {
                    let mut bytes = [0; 4096];
                    file.read(&mut bytes).map(|len| {
                        text.extend(&bytes[..len]);
                        len == 0 || text.len() > MOST
                    })
                }
                Self::Send(file, text, sent) => file.write(&text[*sent..]).map(|len| {
                    *sent += len;
                    len == 0 || *sent == text.len()
                }),
            };
            match result {
                Ok(true) => return true,
                Ok(false) => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return error.kind() != ErrorKind::WouldBlock,
            }
        }
    }
}

#[derive(Default)]
pub struct Clipboard {
    managers: Option<(WlDataDeviceManager, Option<Manager>)>,
    device: Option<WlDataDevice>,
    primary_device: Option<ZwpPrimarySelectionDeviceV1>,
    offer: Option<WlDataOffer>,
    primary_offer: Option<ZwpPrimarySelectionOfferV1>,
    above: Option<Above>,
    transfers: Vec<Transfer>,
}

impl Clipboard {
    pub fn connect(
        &mut self,
        manager: WlDataDeviceManager,
        primary: Option<Manager>,
        seat: &WlSeat,
        handle: &QueueHandle<State>,
    ) {
        self.device = Some(manager.get_data_device(seat, handle, ()));
        self.primary_device = primary
            .as_ref()
            .map(|primary| primary.get_device(seat, handle, ()));
        self.managers = Some((manager, primary));
    }

    pub fn copy(
        &mut self,
        selection: Selection,
        text: &str,
        serial: u32,
        handle: &QueueHandle<State>,
    ) {
        let text: Arc<str> = text.into();
        let Some((manager, primary)) = &self.managers else {
            return;
        };
        match selection {
            Selection::Clipboard => {
                let source = manager.create_data_source(handle, text);
                TEXT.iter().for_each(|kind| source.offer((*kind).into()));
                if let Some(device) = &self.device {
                    device.set_selection(Some(&source), serial);
                }
            }
            Selection::Primary => {
                if let Some((manager, device)) = primary.as_ref().zip(self.primary_device.as_ref())
                {
                    let source = manager.create_source(handle, text);
                    TEXT.iter().for_each(|kind| source.offer((*kind).into()));
                    device.set_selection(Some(&source), serial);
                }
            }
        }
    }

    pub fn copy_png(&mut self, png: Vec<u8>, serial: u32, handle: &QueueHandle<State>) {
        if let Some(((manager, _), device)) = self.managers.as_ref().zip(self.device.as_ref()) {
            let source = manager.create_data_source(handle, Png(png.into()));
            source.offer(PNG.into());
            device.set_selection(Some(&source), serial);
        }
    }

    pub fn paste(&mut self, selection: Selection) -> io::Result<()> {
        let (ours, theirs) = io::pipe()?;
        let is_asked = match selection {
            Selection::Clipboard => self.offer.as_ref().and_then(|offer| {
                let kind = offer.data::<Kinds>()?.text()?;
                offer.receive(kind.into(), theirs.as_fd());
                Some(())
            }),
            Selection::Primary => self.primary_offer.as_ref().and_then(|offer| {
                let kind = offer.data::<Kinds>()?.text()?;
                offer.receive(kind.into(), theirs.as_fd());
                Some(())
            }),
        };
        if is_asked.is_some() {
            let ours = OwnedFd::from(ours);
            system::never_wait(&ours)?;
            let transfer = Transfer::Receive(File::from(ours), Vec::new(), None);
            self.transfers.push(transfer);
        }
        Ok(())
    }

    pub fn pull(
        &mut self,
        paths: &[PathBuf],
        from: &WlSurface,
        serial: u32,
        handle: &QueueHandle<State>,
    ) {
        let Some(((manager, _), device)) = self.managers.as_ref().zip(self.device.as_ref()) else {
            return;
        };
        let files = Files {
            addresses: files::to_addresses(paths).into(),
            lines: files::to_lines(paths).into(),
        };
        let source = manager.create_data_source(handle, files);
        source.offer(FILES.into());
        TEXT.iter().for_each(|kind| source.offer((*kind).into()));
        source.set_actions(DndAction::Copy | DndAction::Move);
        device.start_drag(Some(&source), from, None, serial);
    }

    pub fn wish(&mut self, wish: Wish) {
        let Some(above) = self.above.as_mut().filter(|it| it.wish != Some(wish)) else {
            return;
        };
        above.wish = Some(wish);
        let kind = above.offer.data::<Kinds>().and_then(Kinds::things);
        let kind = kind.filter(|_| wish != Wish::Nothing);
        let (all, best) = match wish {
            Wish::Nothing => (DndAction::empty(), DndAction::empty()),
            Wish::Copy => (DndAction::Copy, DndAction::Copy),
            Wish::Move => (DndAction::Copy | DndAction::Move, DndAction::Move),
        };
        above.offer.accept(above.serial, kind.map(String::from));
        above.offer.set_actions(all, best);
    }

    fn receive_dropped(&mut self) -> io::Result<()> {
        let Some(above) = self.above.take() else {
            return Ok(());
        };
        let Some(kind) = above.offer.data::<Kinds>().and_then(Kinds::things) else {
            above.offer.destroy();
            return Ok(());
        };
        let (ours, theirs) = io::pipe()?;
        above.offer.receive(kind.into(), theirs.as_fd());
        let ours = OwnedFd::from(ours);
        system::never_wait(&ours)?;
        let coming = Coming {
            offer: above.offer,
            place: above.place,
            is_move: above.action == DndAction::Move,
            are_files: kind == FILES,
        };
        let transfer = Transfer::Receive(File::from(ours), Vec::new(), Some(coming));
        self.transfers.push(transfer);
        Ok(())
    }

    fn send(&mut self, kind: &str, text: &Arc<str>, file: OwnedFd) {
        let is_known = kind == FILES || TEXT.iter().any(|it| it.eq_ignore_ascii_case(kind));
        if is_known {
            self.send_bytes(Arc::clone(text).into(), file);
        }
    }

    fn send_bytes(&mut self, bytes: Arc<[u8]>, file: OwnedFd) {
        if !bytes.is_empty() && system::never_wait(&file).is_ok() {
            let transfer = Transfer::Send(File::from(file), bytes, 0);
            self.transfers.push(transfer);
        }
    }

    /// What has to be waited for, and whether it is to write there.
    pub fn files(&self) -> Vec<(BorrowedFd<'_>, bool)> {
        let files = self.transfers.iter().map(|transfer| match transfer {
            Transfer::Receive(file, ..) => (file.as_fd(), false),
            Transfer::Send(file, ..) => (file.as_fd(), true),
        });
        files.collect()
    }

    /// Goes on with those that are ready, and returns what has come.
    pub fn transfer(&mut self, ready: &[bool]) -> Vec<Event> {
        let mut events = Vec::new();
        let mut ready = ready.iter().copied();
        self.transfers.retain_mut(|transfer| {
            if !ready.next().unwrap_or(false) || !transfer.go_on() {
                return true;
            }
            if let Transfer::Receive(_, text, coming) = transfer {
                let text = std::mem::take(text);
                events.push(match coming.take() {
                    Some(coming) => coming.end(&text),
                    None => Event::Pasted(text),
                });
            }
            false
        });
        events
    }
}

macro_rules! dispatch {
    ($interface:ty, $event:ty, $data:ty, |$state:ident, $proxy:ident, $value:ident, $with:ident| $body:expr) => {
        impl Dispatch<$interface, $data> for State {
            fn event(
                $state: &mut Self,
                $proxy: &$interface,
                $value: $event,
                $with: &$data,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                $body
            }
        }
    };
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let clipboard = &mut state.clipboard;
        match event {
            wl_data_device::Event::Selection { id } => {
                let old = std::mem::replace(&mut clipboard.offer, id);
                old.inspect(WlDataOffer::destroy);
            }
            wl_data_device::Event::Enter {
                serial,
                x,
                y,
                id: Some(offer),
                ..
            } => {
                let has_files = offer.data::<Kinds>().is_some_and(Kinds::has_files);
                clipboard.above = Some(Above {
                    offer,
                    serial,
                    place: (x, y),
                    wish: None,
                    action: DndAction::empty(),
                });
                state.events.push_back(Event::Above((x, y), has_files));
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(above) = &mut clipboard.above {
                    above.place = (x, y);
                    let has_files = above.offer.data::<Kinds>().is_some_and(Kinds::has_files);
                    state.events.push_back(Event::Above((x, y), has_files));
                }
            }
            wl_data_device::Event::Leave => {
                if let Some(above) = clipboard.above.take() {
                    above.offer.destroy();
                    state.events.push_back(Event::Gone);
                }
            }
            wl_data_device::Event::Drop => {
                // Without a pipe, nothing comes, as if it had been let go elsewhere.
                let _ = clipboard.receive_dropped();
                state.events.push_back(Event::Gone);
            }
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Kinds::default()),
    ]);
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpPrimarySelectionDeviceV1,
        event: primary_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let primary_device::Event::Selection { id } = event {
            let old = std::mem::replace(&mut state.clipboard.primary_offer, id);
            old.inspect(ZwpPrimarySelectionOfferV1::destroy);
        }
    }

    event_created_child!(State, ZwpPrimarySelectionDeviceV1, [
        primary_device::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, Kinds::default()),
    ]);
}

dispatch!(
    WlDataOffer,
    wl_data_offer::Event,
    Kinds,
    |state, offer, event, kinds| {
        match event {
            wl_data_offer::Event::Offer { mime_type } => kinds.add(mime_type),
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(action),
            } => {
                let above = state.clipboard.above.as_mut();
                if let Some(above) = above.filter(|above| above.offer == *offer) {
                    above.action = action;
                }
            }
            _ => {}
        }
    }
);
dispatch!(
    ZwpPrimarySelectionOfferV1,
    primary_offer::Event,
    Kinds,
    |_state, _offer, event, kinds| {
        if let primary_offer::Event::Offer { mime_type } = event {
            kinds.add(mime_type);
        }
    }
);
dispatch!(
    WlDataSource,
    wl_data_source::Event,
    Arc<str>,
    |state, source, event, text| {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                state.clipboard.send(&mime_type, text, fd);
            }
            wl_data_source::Event::Cancelled => source.destroy(),
            _ => {}
        }
    }
);
dispatch!(
    WlDataSource,
    wl_data_source::Event,
    Png,
    |state, source, event, png| {
        match event {
            wl_data_source::Event::Send { mime_type, fd } if mime_type == PNG => {
                state.clipboard.send_bytes(Arc::clone(&png.0), fd);
            }
            wl_data_source::Event::Cancelled => {
                source.destroy();
                state.events.push_back(Event::Replaced);
            }
            _ => {}
        }
    }
);
dispatch!(
    WlDataSource,
    wl_data_source::Event,
    Files,
    |state, source, event, files| {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let text = match mime_type.as_str() {
                    FILES => &files.addresses,
                    _ => &files.lines,
                };
                state.clipboard.send(&mime_type, text, fd);
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                source.destroy();
            }
            _ => {}
        }
    }
);
dispatch!(
    ZwpPrimarySelectionSourceV1,
    primary_source::Event,
    Arc<str>,
    |state, source, event, text| {
        match event {
            primary_source::Event::Send { mime_type, fd } => {
                state.clipboard.send(&mime_type, text, fd);
            }
            primary_source::Event::Cancelled => source.destroy(),
            _ => {}
        }
    }
);
delegate_noop!(State: WlDataDeviceManager);
delegate_noop!(State: Manager);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_kind_of_text_is_taken() {
        let kinds = Kinds::default();
        assert_eq!(kinds.text(), None);
        kinds.add("image/png".into());
        kinds.add("text/plain".into());
        assert_eq!(kinds.text(), Some("text/plain"));
        kinds.add("text/plain;charset=UTF-8".into());
        assert_eq!(kinds.text(), Some("text/plain;charset=utf-8"));
    }

    /// Both ends are in the same program, and the text is longer than a pipe.
    #[test]
    fn a_program_can_paste_its_own_text() {
        let (ours, theirs) = io::pipe().unwrap();
        let mut clipboard = Clipboard::default();
        let ours = OwnedFd::from(ours);
        system::never_wait(&ours).unwrap();
        let receive = Transfer::Receive(File::from(ours), Vec::new(), None);
        clipboard.transfers.push(receive);
        let text: Arc<str> = "a text ".repeat(100_000).into();
        clipboard.send("text/plain", &text, theirs.into());
        assert_eq!(clipboard.files().len(), 2);
        let mut events = Vec::new();
        for _ in 0..10_000 {
            events.extend(clipboard.transfer(&[true, true]));
            if !events.is_empty() {
                break;
            }
        }
        let is_all = matches!(&events[..], [Event::Pasted(it)] if it == text.as_bytes());
        assert!(is_all && clipboard.transfers.is_empty());
    }
}
