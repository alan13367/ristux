//! The network card in use.

use super::{EthernetFrame, MacAddr, test::TestCard};
use crate::drivers::{rtl8168, virtio_net};

pub enum Device {
    /// This computer has no card that the system supports.
    None,
    Virtio(virtio_net::Nic),
    Realtek(rtl8168::Nic),
    Test(TestCard),
}

impl Device {
    pub fn probe() -> Self {
        if let Some(nic) = virtio_net::probe() {
            return Self::Virtio(nic);
        }
        rtl8168::probe().map_or(Self::None, Self::Realtek)
    }

    pub fn mac(&self) -> Option<MacAddr> {
        match self {
            Self::None => None,
            Self::Virtio(nic) => Some(nic.mac()),
            Self::Realtek(nic) => Some(nic.mac()),
            Self::Test(card) => Some(card.mac),
        }
    }

    /// Whether there is a cable with something at its other end.
    pub fn has_link(&self) -> bool {
        match self {
            Self::None => false,
            Self::Virtio(_) | Self::Test(_) => true,
            Self::Realtek(nic) => nic.has_link(),
        }
    }

    /// Queues a frame. Returns false if there is no room at the moment. A frame that can
    /// never be sent is lost.
    pub fn transmit(&mut self, frame: &EthernetFrame) -> bool {
        match self {
            Self::None => true,
            Self::Virtio(nic) => nic.transmit(frame),
            Self::Realtek(nic) => nic.transmit(frame),
            Self::Test(card) => card.transmit(frame),
        }
    }

    pub fn receive(&mut self) -> Option<EthernetFrame> {
        match self {
            Self::None => None,
            Self::Virtio(nic) => nic.receive(),
            Self::Realtek(nic) => nic.receive(),
            Self::Test(card) => card.incoming.pop_front(),
        }
    }
}
