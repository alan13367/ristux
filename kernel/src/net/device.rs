//! The network card in use.

use super::{EthernetFrame, MacAddr};
use crate::drivers::{rtl8168, virtio_net::VirtioNetDriver};

pub(super) enum Device {
    /// Also stands in for a card when the computer has none.
    Virtio(VirtioNetDriver),
    Realtek(rtl8168::Nic),
}

impl Device {
    pub(super) fn probe() -> Self {
        if let Some(driver) = VirtioNetDriver::probe() {
            return Self::Virtio(driver);
        }
        match rtl8168::probe() {
            Some(nic) => Self::Realtek(nic),
            None => Self::software(),
        }
    }

    pub(super) fn software() -> Self {
        Self::Virtio(VirtioNetDriver::software_fallback())
    }

    pub(super) fn mac(&self) -> MacAddr {
        match self {
            Self::Virtio(driver) => driver.mac(),
            Self::Realtek(nic) => nic.mac(),
        }
    }

    pub(super) fn is_hardware(&self) -> bool {
        match self {
            Self::Virtio(driver) => driver.is_hardware(),
            Self::Realtek(_) => true,
        }
    }

    /// Whether this is a card on a real network. The VirtIO driver instead
    /// assumes the addresses of QEMU's built-in network.
    pub(super) fn is_physical(&self) -> bool {
        matches!(self, Self::Realtek(_))
    }

    pub(super) fn has_link(&self) -> bool {
        match self {
            Self::Virtio(_) => true,
            Self::Realtek(nic) => nic.has_link(),
        }
    }

    pub(super) fn transmit(&mut self, frame: EthernetFrame) {
        match self {
            Self::Virtio(driver) => driver.transmit(frame),
            // A dropped frame is like one lost on the wire: the sender retries.
            Self::Realtek(nic) => {
                nic.transmit(&frame);
            }
        }
    }

    pub(super) fn poll_rx(&mut self) -> Option<EthernetFrame> {
        match self {
            Self::Virtio(driver) => driver.poll_rx(),
            Self::Realtek(nic) => nic.receive(),
        }
    }

    /// Delivers a frame as if it had arrived. Only for the self-tests.
    pub(super) fn inject_rx(&mut self, frame: EthernetFrame) {
        if let Self::Virtio(driver) = self {
            driver.inject_rx(frame);
        }
    }

    /// Takes a frame that was sent without a card. Only for the self-tests.
    pub(super) fn pop_tx(&mut self) -> Option<EthernetFrame> {
        match self {
            Self::Virtio(driver) => driver.pop_tx(),
            Self::Realtek(_) => None,
        }
    }
}
