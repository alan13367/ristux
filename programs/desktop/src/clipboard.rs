//! What was copied, and what was selected with the mouse.
//!
//! The text stays with its program, and goes from there to the one that pastes, through a pipe.
//! Only the program with the keyboard hears that there is something. So a program in the
//! background can neither read nor replace it.

use std::sync::{Mutex, PoisonError};

use wayland_protocols::wp::primary_selection::zv1::server::{
    zwp_primary_selection_device_manager_v1::{self, ZwpPrimarySelectionDeviceManagerV1},
    zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
    zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1},
    zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    backend::ClientId,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{self, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_surface::WlSurface,
    },
};

use crate::desktop::Desktop;

/// The kinds of data that a program has, such as `text/plain`.
type Kinds = Mutex<Vec<String>>;

/// More than any program has, and longer than any name of them.
const MOST_KINDS: usize = 128;
const LONGEST_KIND: usize = 256;

#[derive(Default)]
pub struct Clipboard {
    copied: Option<WlDataSource>,
    selected: Option<ZwpPrimarySelectionSourceV1>,
    devices: Vec<WlDataDevice>,
    selection_devices: Vec<ZwpPrimarySelectionDeviceV1>,
}

impl Desktop {
    /// Tells a program what there is before it gets the keyboard.
    pub fn offer_clipboard(&self, surface: &WlSurface) {
        for device in &self.clipboard.devices {
            if device.id().same_client_as(&surface.id()) {
                self.offer_copied(device);
            }
        }
        for device in &self.clipboard.selection_devices {
            if device.id().same_client_as(&surface.id()) {
                self.offer_selected(device);
            }
        }
    }

    /// Whether the keyboard belongs to the program with this object.
    fn is_active(&self, object: &impl Resource) -> bool {
        let surface = self.keyboard_surface();
        surface.is_some_and(|surface| surface.id().same_client_as(&object.id()))
    }
}

/// Both kinds have a protocol of their own, with the same requests.
macro_rules! selection {
    (
        $current:ident, $devices:ident, $offer:ident, $replace:ident,
        $manager:ident $manager_module:ident $create:ident $get:ident,
        $device:ident $device_module:ident,
        $source:ident $source_module:ident,
        $offered:ident $offer_module:ident
    ) => {
        impl Desktop {
            fn $offer(&self, device: &$device) {
                let Some(source) = &self.clipboard.$current else {
                    device.selection(None);
                    return;
                };
                let Some(client) = device.client() else {
                    return;
                };
                let version = device.version();
                let offer = client.create_resource::<$offered, $source, Self>(
                    &self.display,
                    version,
                    source.clone(),
                );
                let Ok(offer) = offer else {
                    return;
                };
                device.data_offer(&offer);
                if let Some(kinds) = source.data::<Kinds>() {
                    let kinds = kinds.lock().unwrap_or_else(PoisonError::into_inner);
                    kinds.iter().for_each(|kind| offer.offer(kind.clone()));
                }
                device.selection(Some(&offer));
            }
        }

        impl GlobalDispatch<$manager, ()> for Desktop {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$manager>,
                (): &(),
                data: &mut DataInit<Self>,
            ) {
                data.init(resource, ());
            }
        }

        impl Dispatch<$manager, ()> for Desktop {
            fn request(
                desktop: &mut Self,
                _: &Client,
                _: &$manager,
                request: $manager_module::Request,
                (): &(),
                _: &DisplayHandle,
                data: &mut DataInit<Self>,
            ) {
                match request {
                    $manager_module::Request::$create { id } => {
                        data.init(id, Kinds::default());
                    }
                    $manager_module::Request::$get { id, .. } => {
                        let device = data.init(id, ());
                        if desktop.is_active(&device) {
                            desktop.$offer(&device);
                        }
                        desktop.clipboard.$devices.push(device);
                    }
                    _ => {}
                }
            }
        }

        impl Dispatch<$source, Kinds> for Desktop {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &$source,
                request: $source_module::Request,
                kinds: &Kinds,
                _: &DisplayHandle,
                _: &mut DataInit<Self>,
            ) {
                if let $source_module::Request::Offer { mime_type } = request {
                    let mut kinds = kinds.lock().unwrap_or_else(PoisonError::into_inner);
                    if kinds.len() < MOST_KINDS && mime_type.len() <= LONGEST_KIND {
                        kinds.push(mime_type);
                    }
                }
            }

            fn destroyed(desktop: &mut Self, _: ClientId, source: &$source, _: &Kinds) {
                if desktop.clipboard.$current.as_ref() == Some(source) {
                    desktop.clipboard.$current = None;
                    for device in &desktop.clipboard.$devices {
                        if desktop.is_active(device) {
                            device.selection(None);
                        }
                    }
                }
            }
        }

        impl Dispatch<$offered, $source> for Desktop {
            fn request(
                desktop: &mut Self,
                _: &Client,
                _: &$offered,
                request: $offer_module::Request,
                source: &$source,
                _: &DisplayHandle,
                _: &mut DataInit<Self>,
            ) {
                // Something else may have been copied since, and then there is nothing to get.
                if let $offer_module::Request::Receive { mime_type, fd } = request
                    && desktop.clipboard.$current.as_ref() == Some(source)
                {
                    source.send(mime_type, std::os::fd::AsFd::as_fd(&fd));
                }
            }
        }

        impl Desktop {
            /// Replaces what was there. A program without the keyboard cannot do that.
            fn $replace(&mut self, device: &$device, source: Option<$source>) {
                if !self.is_active(device) {
                    if let Some(source) = source {
                        source.cancelled();
                    }
                    return;
                }
                if self.clipboard.$current == source {
                    return;
                }
                let last = std::mem::replace(&mut self.clipboard.$current, source);
                if let Some(last) = last.filter(|last| last.is_alive()) {
                    last.cancelled();
                }
                let devices = self.clipboard.$devices.iter();
                devices
                    .filter(|it| self.is_active(*it))
                    .for_each(|it| self.$offer(it));
            }
        }
    };
}

selection!(
    copied, devices, offer_copied, copy,
    WlDataDeviceManager wl_data_device_manager CreateDataSource GetDataDevice,
    WlDataDevice wl_data_device,
    WlDataSource wl_data_source,
    WlDataOffer wl_data_offer
);
selection!(
    selected, selection_devices, offer_selected, select,
    ZwpPrimarySelectionDeviceManagerV1 zwp_primary_selection_device_manager_v1
        CreateSource GetDevice,
    ZwpPrimarySelectionDeviceV1 zwp_primary_selection_device_v1,
    ZwpPrimarySelectionSourceV1 zwp_primary_selection_source_v1,
    ZwpPrimarySelectionOfferV1 zwp_primary_selection_offer_v1
);

impl Dispatch<WlDataDevice, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        device: &WlDataDevice,
        request: wl_data_device::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        match request {
            wl_data_device::Request::SetSelection { source, .. } => desktop.copy(device, source),
            // Pulling things from one window to another comes later.
            wl_data_device::Request::StartDrag {
                source: Some(source),
                ..
            } => source.cancelled(),
            _ => {}
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, device: &WlDataDevice, (): &()) {
        desktop.clipboard.devices.retain(|other| other != device);
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        device: &ZwpPrimarySelectionDeviceV1,
        request: zwp_primary_selection_device_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        if let zwp_primary_selection_device_v1::Request::SetSelection { source, .. } = request {
            desktop.select(device, source);
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, device: &ZwpPrimarySelectionDeviceV1, (): &()) {
        desktop
            .clipboard
            .selection_devices
            .retain(|other| other != device);
    }
}
