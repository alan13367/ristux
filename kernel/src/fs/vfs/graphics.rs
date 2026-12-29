//! The files that say which GPU there is, and which device leads to it. The library that all
//! programs for GPUs use looks for these.

use alloc::{boxed::Box, format, string::String};

use super::{NewContent, Vfs, device_metadata};
use crate::{
    drivers::pci::PciDevice,
    fs::{DeviceKind, FsResult},
    security::Credentials,
};

/// Adds `/dev/dri/renderD128`, and the files about it and about the screen below `/sys`.
pub fn add_graphics(device: &PciDevice) {
    let result = super::with_vfs(|vfs| vfs.add_graphics(device));
    if let Err(err) = result {
        crate::println!("The GPU has no files: {}.", err);
    }
}

impl Vfs {
    fn add_graphics(&mut self, device: &PciDevice) -> FsResult<()> {
        let kind = DeviceKind::Graphics;
        let (devices, dir) = self.devices("/dev/dri")?;
        devices.add_device(dir, "renderD128", device_metadata(kind), kind)?;

        let slot = format!(
            "{:04x}:{:02x}:{:02x}.{}",
            0, device.bus, device.slot, device.func
        );
        let place = format!("/sys/devices/pci0000:00/{slot}");
        let [maker, part] = device.subsystem();
        let class = device.class;
        for (name, text) in [
            ("vendor", format!("{:#06x}\n", device.vendor_id)),
            ("device", format!("{:#06x}\n", device.device_id)),
            ("subsystem_vendor", format!("{:#06x}\n", maker)),
            ("subsystem_device", format!("{:#06x}\n", part)),
            ("revision", format!("{:#04x}\n", device.revision())),
            ("class", format!("{class:#08x}\n")),
            (
                "uevent",
                format!(
                    "DRIVER=xe\nPCI_CLASS={class:X}\nPCI_ID={:04X}:{:04X}\n\
                     PCI_SUBSYS_ID={:04X}:{:04X}\nPCI_SLOT_NAME={slot}\n",
                    device.vendor_id, device.device_id, maker, part
                ),
            ),
        ] {
            self.add_text(&format!("{place}/{name}"), text)?;
        }
        self.ensure_directory("/sys/bus/pci")?;
        self.ensure_directory("/sys/dev/char")?;
        self.ensure_directory("/sys/class/drm")?;
        self.add_link(&format!("{place}/subsystem"), "../../../bus/pci")?;
        // Intel's driver for video reads this, and breaks in the sandbox of Firefox without it.
        self.ensure_directory("/sys/bus/pci/drivers/xe")?;
        self.add_link(&format!("{place}/driver"), "../../../bus/pci/drivers/xe")?;
        for (name, minor) in [("card0", 0), ("renderD128", 128)] {
            let node = format!("{place}/drm/{name}");
            self.add_text(&format!("{node}/dev"), format!("226:{minor}\n"))?;
            let event =
                format!("MAJOR=226\nMINOR={minor}\nDEVNAME=dri/{name}\nDEVTYPE=drm_minor\n");
            self.add_text(&format!("{node}/uevent"), event)?;
            self.add_link(&format!("{node}/device"), &format!("../../../{slot}"))?;
            let target = format!("../../devices/pci0000:00/{slot}/drm/{name}");
            self.add_link(&format!("/sys/dev/char/226:{minor}"), &target)?;
            self.add_link(&format!("/sys/class/drm/{name}"), &target)?;
        }
        Ok(())
    }

    /// This happens once, so the text may stay for ever.
    fn add_text(&mut self, path: &str, text: String) -> FsResult<()> {
        self.add_boot_file(path, Box::leak(text.into_boxed_str()).as_bytes())
    }

    fn add_link(&mut self, path: &str, target: &str) -> FsResult<()> {
        let content = NewContent::Symlink(target);
        self.create(path.into(), content, 0o777, Credentials::root())?;
        Ok(())
    }
}
