//! Text that goes from one program to another: what the user has copied, and what is marked.
//!
//! The text goes through a pipe, and the other program may be slow, or this one itself. So nothing
//! here waits for it.

use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::{Arc, Mutex},
};

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_seat::WlSeat,
    },
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1 as Manager,
    zwp_primary_selection_device_v1::{self as primary_device, ZwpPrimarySelectionDeviceV1},
    zwp_primary_selection_offer_v1::{self as primary_offer, ZwpPrimarySelectionOfferV1},
    zwp_primary_selection_source_v1::{self as primary_source, ZwpPrimarySelectionSourceV1},
};

use crate::{State, system};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selection {
    /// What the user has copied.
    Clipboard,
    /// What is marked, for the middle button of the mouse.
    Primary,
}

/// The names for text, the best one first.
const TEXT: [&str; 4] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
];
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

    fn text(&self) -> Option<&'static str> {
        let kinds = self.0.lock().ok()?;
        TEXT.into_iter()
            .find(|text| kinds.iter().any(|kind| kind.eq_ignore_ascii_case(text)))
    }
}

enum Transfer {
    Receive(File, Vec<u8>),
    /// With how much has been sent.
    Send(File, Arc<str>, usize),
}

impl Transfer {
    /// Goes on, and returns whether that was all.
    fn go_on(&mut self) -> bool {
        loop {
            let result = match self {
                Self::Receive(file, text) => {
                    let mut bytes = [0; 4096];
                    file.read(&mut bytes).map(|len| {
                        text.extend(&bytes[..len]);
                        len == 0 || text.len() > MOST
                    })
                }
                Self::Send(file, text, sent) => file.write(&text.as_bytes()[*sent..]).map(|len| {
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
            let transfer = Transfer::Receive(File::from(ours), Vec::new());
            self.transfers.push(transfer);
        }
        Ok(())
    }

    fn send(&mut self, kind: &str, text: &Arc<str>, file: OwnedFd) {
        let is_text = TEXT.iter().any(|it| it.eq_ignore_ascii_case(kind));
        if is_text && !text.is_empty() && system::never_wait(&file).is_ok() {
            let transfer = Transfer::Send(File::from(file), Arc::clone(text), 0);
            self.transfers.push(transfer);
        }
    }

    /// What has to be waited for, and whether it is to write there.
    pub fn files(&self) -> Vec<(BorrowedFd<'_>, bool)> {
        let files = self.transfers.iter().map(|transfer| match transfer {
            Transfer::Receive(file, _) => (file.as_fd(), false),
            Transfer::Send(file, ..) => (file.as_fd(), true),
        });
        files.collect()
    }

    /// Goes on with those that are ready, and returns the texts that have come.
    pub fn transfer(&mut self, ready: &[bool]) -> Vec<Vec<u8>> {
        let mut texts = Vec::new();
        let mut ready = ready.iter().copied();
        self.transfers.retain_mut(|transfer| {
            if !ready.next().unwrap_or(false) || !transfer.go_on() {
                return true;
            }
            if let Transfer::Receive(_, text) = transfer {
                texts.push(std::mem::take(text));
            }
            false
        });
        texts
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
        if let wl_data_device::Event::Selection { id } = event {
            let old = std::mem::replace(&mut state.clipboard.offer, id);
            old.inspect(WlDataOffer::destroy);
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
    |_state, _offer, event, kinds| {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            kinds.add(mime_type);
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
        let receive = Transfer::Receive(File::from(ours), Vec::new());
        clipboard.transfers.push(receive);
        let text: Arc<str> = "a text ".repeat(100_000).into();
        clipboard.send("text/plain", &text, theirs.into());
        assert_eq!(clipboard.files().len(), 2);
        let mut texts = Vec::new();
        for _ in 0..10_000 {
            texts.extend(clipboard.transfer(&[true, true]));
            if !texts.is_empty() {
                break;
            }
        }
        assert!(texts == [text.as_bytes()] && clipboard.transfers.is_empty());
    }
}
