//! Pictures that programs have drawn with the GPU: `linux-dmabuf`. They stay in the memory of the
//! GPU, which also draws them on the screen, so nobody copies them.
//!
//! A program gives its picture away before the GPU has finished it. What it changes with it waits
//! until then (`Desktop::go_on`), so a slow program does not stop the others.

use std::{
    fs::File,
    io::Write,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    sync::{Arc, Mutex, PoisonError},
};

use wayland_protocols::wp::linux_dmabuf::zv1::server::{
    zwp_linux_buffer_params_v1::{self, Error, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_feedback_v1::{self, TrancheFlags, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    protocol::wl_buffer::WlBuffer,
};

use crate::{
    desktop::Desktop,
    pixels::{Foreign, Place, Tiles},
    surfaces::{Buffer, LONGEST},
    system,
};
use ristux_gpu::{Buffer as Memory, Device};

const DEVICE: &str = "/dev/dri/renderD128";
/// Blue, green, red, and the opacity, or a byte that means nothing
const CLEAR: u32 = u32::from_le_bytes(*b"AR24");
const OPAQUE: u32 = u32::from_le_bytes(*b"XR24");
const FORMATS: [u32; 2] = [CLEAR, OPAQUE];
/// How the pixels are ordered, with Linux's names for it, the best one first
const INTEL: u64 = 1 << 56;
const ORDERS: [(u64, Tiles); 3] = [
    (INTEL | 2, Tiles::Y),
    (INTEL | 1, Tiles::X),
    (0, Tiles::None),
];

/// The GPU, and what programs have to know to draw for it.
pub struct Graphics {
    device: Arc<Device>,
    /// The number of the device
    number: [u8; 8],
    /// All formats with all orders, in memory for the programs
    table: OwnedFd,
}

/// Memory of a program on the GPU
pub struct Drawn {
    memory: Memory,
    /// It can be read when the picture is finished.
    file: OwnedFd,
    offset: u32,
    row: u32,
    tiles: Tiles,
}

/// One plane, as the program has described it.
struct Plane {
    file: OwnedFd,
    offset: u32,
    row: u32,
    order: u64,
}

/// What a program has said about its next buffer.
#[derive(Default)]
pub struct Description {
    planes: Vec<(u32, Plane)>,
    is_used: bool,
}

fn pairs() -> impl Iterator<Item = (u32, u64)> {
    let orders = ORDERS.iter().map(|(order, _)| *order);
    orders.flat_map(|order| FORMATS.map(|format| (format, order)))
}

impl Graphics {
    pub fn new(device: &Arc<Device>) -> std::io::Result<Self> {
        let mut table = File::from(system::memory(c"formats")?);
        for (format, order) in pairs() {
            let mut entry = [0; 16];
            entry[..4].copy_from_slice(&format.to_le_bytes());
            entry[8..].copy_from_slice(&order.to_le_bytes());
            table.write_all(&entry)?;
        }
        Ok(Self {
            device: Arc::clone(device),
            number: std::fs::metadata(DEVICE)?.rdev().to_ne_bytes(),
            table: table.into(),
        })
    }

    fn describe(&self, feedback: &ZwpLinuxDmabufFeedbackV1) {
        let count = pairs().count() as u16;
        let all: Vec<u8> = (0..count).flat_map(u16::to_ne_bytes).collect();
        feedback.format_table(self.table.as_fd(), u32::from(count) * 16);
        feedback.main_device(self.number.to_vec());
        feedback.tranche_target_device(self.number.to_vec());
        feedback.tranche_flags(TrancheFlags::empty());
        feedback.tranche_formats(all);
        feedback.tranche_done();
        feedback.done();
    }
}

impl Drawn {
    /// Whether nobody draws there any more.
    pub fn is_finished(&self) -> bool {
        let ready = system::wait(&[self.file.as_fd()], Some(0));
        // Waiting does not help after an error.
        ready.map_or(true, |ready| ready[0])
    }

    pub fn file(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Foreign for Drawn {
    fn place(&self) -> Place {
        Place {
            address: self.memory.address + u64::from(self.offset),
            row: self.row,
            tiles: self.tiles,
            is_shared: true,
        }
    }
}

/// How the pixels lie in memory, if a picture of this size fits into so many bytes.
fn check(order: u64, size: (i32, i32), offset: u32, row: u32, len: usize) -> Result<Tiles, Error> {
    /// More than the hardware can describe
    const LONGEST_ROW: u32 = 1 << 17;
    let known = ORDERS.iter().find(|(known, _)| *known == order);
    let tiles = known.ok_or(Error::InvalidFormat)?.1;
    // How long the rows of tiles are, how many rows there are, and where pictures can start
    let (unit, rows, start) = match tiles {
        Tiles::None => (4, 1, 64),
        Tiles::X => (512, 8, 4096),
        Tiles::Y => (128, 32, 4096),
    };
    let sizes = 1..=LONGEST;
    if !sizes.contains(&size.0) || !sizes.contains(&size.1) {
        return Err(Error::InvalidDimensions);
    }
    let (width, height) = (size.0 as u32 * 4, (size.1 as u32).next_multiple_of(rows));
    let is_even = row.is_multiple_of(unit) && offset.is_multiple_of(start);
    let last = if tiles == Tiles::None { width } else { row };
    let end = u64::from(offset) + u64::from(row) * u64::from(height - 1) + u64::from(last);
    if !is_even || row < width || row > LONGEST_ROW || end > len as u64 {
        return Err(Error::OutOfBounds);
    }
    Ok(tiles)
}

/// Makes a buffer of a description, or says what is wrong with it. `InvalidWlBuffer` is the only
/// error that is not a mistake of the program.
fn make(
    desktop: &Desktop,
    planes: Vec<(u32, Plane)>,
    size: (i32, i32),
    format: u32,
    has_flags: bool,
) -> Result<Buffer, Error> {
    let [(0, plane)] = <[_; 1]>::try_from(planes).map_err(|_| Error::Incomplete)? else {
        return Err(Error::Incomplete);
    };
    if !FORMATS.contains(&format) {
        return Err(Error::InvalidFormat);
    }
    let failed = Error::InvalidWlBuffer;
    let graphics = desktop.graphics.as_ref().ok_or(failed)?;
    let memory = graphics
        .device
        .take(plane.file.as_fd())
        .map_err(|_| failed)?;
    let tiles = check(plane.order, size, plane.offset, plane.row, memory.len)?;
    if has_flags {
        // Upside down, or only every second row. No program for Linux needs that.
        return Err(failed);
    }
    let drawn = Drawn {
        memory,
        file: plane.file,
        offset: plane.offset,
        row: plane.row,
        tiles,
    };
    Ok(Buffer::on_gpu(Arc::new(drawn), size, format == CLEAR))
}

impl GlobalDispatch<ZwpLinuxDmabufV1, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpLinuxDmabufV1>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        let graphics = data.init(resource, ());
        // Newer programs ask for the feedback instead.
        for (format, order) in pairs() {
            match graphics.version() {
                3 => graphics.modifier(format, (order >> 32) as u32, order as u32),
                1 | 2 if order == 0 => graphics.format(format),
                _ => {}
            }
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        _: &ZwpLinuxDmabufV1,
        request: zwp_linux_dmabuf_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        use zwp_linux_dmabuf_v1::Request;
        match request {
            Request::CreateParams { params_id } => {
                data.init(params_id, Mutex::new(Description::default()));
            }
            Request::GetDefaultFeedback { id } | Request::GetSurfaceFeedback { id, .. } => {
                let feedback = data.init(id, ());
                if let Some(graphics) = &desktop.graphics {
                    graphics.describe(&feedback);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwpLinuxDmabufFeedbackV1,
        _: zwp_linux_dmabuf_feedback_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, Mutex<Description>> for Desktop {
    fn request(
        desktop: &mut Self,
        client: &Client,
        resource: &ZwpLinuxBufferParamsV1,
        request: zwp_linux_buffer_params_v1::Request,
        description: &Mutex<Description>,
        display: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        use zwp_linux_buffer_params_v1::Request;
        const MOST_PLANES: u32 = 4;
        let mut description = description.lock().unwrap_or_else(PoisonError::into_inner);
        if description.is_used && !matches!(request, Request::Destroy) {
            resource.post_error(Error::AlreadyUsed, "it was used already");
            return;
        }
        let (id, size, format, has_flags) = match request {
            Request::Add {
                fd,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            } => {
                if plane_idx >= MOST_PLANES {
                    resource.post_error(Error::PlaneIdx, "there are no more than four");
                } else if description
                    .planes
                    .iter()
                    .any(|(index, _)| *index == plane_idx)
                {
                    resource.post_error(Error::PlaneSet, "it is there already");
                } else {
                    let plane = Plane {
                        file: fd,
                        offset,
                        row: stride,
                        order: u64::from(modifier_hi) << 32 | u64::from(modifier_lo),
                    };
                    description.planes.push((plane_idx, plane));
                }
                return;
            }
            Request::Create {
                width,
                height,
                format,
                flags,
            } => (None, (width, height), format, u32::from(flags) != 0),
            Request::CreateImmed {
                buffer_id,
                width,
                height,
                format,
                flags,
            } => (
                Some(buffer_id),
                (width, height),
                format,
                u32::from(flags) != 0,
            ),
            _ => return,
        };
        description.is_used = true;
        let planes = std::mem::take(&mut description.planes);
        match (make(desktop, planes, size, format, has_flags), id) {
            (Ok(buffer), Some(id)) => {
                data.init(id, Arc::new(buffer));
            }
            (Ok(buffer), None) => {
                let made =
                    client.create_resource::<WlBuffer, _, Self>(display, 1, Arc::new(buffer));
                match made {
                    Ok(made) => resource.created(&made),
                    Err(_) => resource.failed(),
                }
            }
            (Err(Error::InvalidWlBuffer), None) => resource.failed(),
            (Err(error), id) => {
                if let Some(id) = id {
                    // It must have something, although the program is stopped now.
                    data.init(id, Arc::new(Buffer::default()));
                }
                resource.post_error(error, "no picture can be made of this");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_must_fit_into_their_memory() {
        let [y, x, rows] = ORDERS.map(|(order, _)| order);
        assert_eq!(check(rows, (100, 10), 0, 400, 4000), Ok(Tiles::None));
        assert_eq!(
            check(rows, (100, 10), 64, 400, 4000),
            Err(Error::OutOfBounds)
        );
        assert_eq!(
            check(rows, (100, 10), 0, 399, 99999),
            Err(Error::OutOfBounds)
        );
        assert_eq!(
            check(rows, (100, 10), 0, 396, 99999),
            Err(Error::OutOfBounds)
        );
        assert_eq!(check(x, (100, 9), 0, 512, 8192), Ok(Tiles::X));
        assert_eq!(check(x, (100, 17), 0, 512, 8192), Err(Error::OutOfBounds));
        assert_eq!(check(y, (32, 33), 4096, 128, 12288), Ok(Tiles::Y));
        assert_eq!(check(y, (32, 33), 128, 128, 12288), Err(Error::OutOfBounds));
        assert_eq!(
            check(y, (32, 33), 4096, 192, 99999),
            Err(Error::OutOfBounds)
        );
        assert_eq!(
            check(rows, (0, 10), 0, 400, 4000),
            Err(Error::InvalidDimensions)
        );
        assert_eq!(
            check(rows, (9, 8193), 0, 400, 4000),
            Err(Error::InvalidDimensions)
        );
        assert_eq!(check(7, (100, 10), 0, 400, 4000), Err(Error::InvalidFormat));
        let huge = check(rows, (100, 8192), u32::MAX & !63, u32::MAX & !3, usize::MAX);
        assert_eq!(huge, Err(Error::OutOfBounds));
    }
}
