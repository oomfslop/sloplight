//! What encoders have to know about the DMA-BUFs of a capture

use std::fmt::Write as _;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::ptr::{self, NonNull};
use std::slice;

use crate::linux_capture::Surface;

/// DRM_FORMAT_MOD_INVALID: only the exporter knows the layout
pub const IMPLICIT_MODIFIER: u64 = 0x00ff_ffff_ffff_ffff;

/// Of the formats with one plane that can be read as they are, 0 for any other
pub fn get_pixel_size(fourcc: u32) -> usize {
    match &fourcc.to_le_bytes() {
        b"XR24" | b"AR24" | b"XB24" | b"AB24" | b"RA24" | b"BA24" | b"XR30" | b"AR30" | b"XB30"
        | b"AB30" => 4,
        b"XR48" | b"AR48" | b"XB48" | b"AB48" | b"XR4H" | b"AR4H" | b"XB4H" | b"AB4H" => 8,
        _ => 0,
    }
}

/// With their indices
pub fn get_planes(surface: &Surface) -> impl Iterator<Item = (usize, &OwnedFd)> {
    let planes = surface.planes.iter().enumerate();
    planes.filter_map(|(id, plane)| Some((id, plane.fd.as_ref()?)))
}

/// Device and inode, equal for descriptors of one buffer
pub fn get_identity(fd: RawFd) -> Option<(u64, u64)> {
    let status = get_status(fd)?;
    Some((status.st_dev as u64, status.st_ino as u64))
}

fn get_status(fd: RawFd) -> Option<libc::stat> {
    let mut status = unsafe { std::mem::zeroed::<libc::stat>() };
    (unsafe { libc::fstat(fd, &mut status) } == 0).then_some(status)
}

/// Waits until the exporter has written all planes, as Vulkan doesn't
pub fn wait_for_producer(surface: &Surface) -> bool {
    if surface.planes[0].fd.is_none() {
        return false;
    }
    get_planes(surface).all(|(_, fd)| {
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let ready = unsafe { libc::poll(&mut poll, 1, 1000) };
            if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return ready > 0 && poll.revents == libc::POLLIN;
        }
    })
}

/// Whether its bytes can be read as rows of pixels
pub fn has_linear_layout(surface: &Surface) -> bool {
    surface.modifier == 0
        || (surface.modifier == IMPLICIT_MODIFIER && !surface.requires_direct_import)
}

pub fn describe(surface: &Surface) -> String {
    let mut text = format!(
        "width={} height={} fourcc={:#x} modifier={:#x} fd_slot_count={} fd_slots=[",
        surface.width,
        surface.height,
        surface.fourcc,
        surface.modifier,
        get_planes(surface).count()
    );
    for (index, (id, _)) in get_planes(surface).enumerate() {
        let plane = &surface.planes[id];
        let separator = if index == 0 { "" } else { "," };
        let _ = write!(
            text,
            "{separator}{id}{{pitch={},offset={}}}",
            plane.pitch, plane.offset
        );
    }
    text + "]"
}

/// The memory of a linear surface, for the CPU to read
pub struct Mapping {
    fd: OwnedFd,
    data: NonNull<u8>,
    size: usize,
    offset: usize,
}

unsafe impl Send for Mapping {}

impl Mapping {
    pub fn new(surface: &Surface) -> Result<Self, &'static str> {
        let pixel_size = get_pixel_size(surface.fourcc);
        let [plane, rest @ ..] = &surface.planes;
        let fd = (plane.fd.as_ref())
            .filter(|_| {
                pixel_size != 0
                    && has_linear_layout(surface)
                    && rest.iter().all(|plane| plane.fd.is_none())
            })
            .ok_or("capture surface is not a supported linear CPU upload")?;
        let (pitch, offset) = (plane.pitch as usize, plane.offset as usize);
        let row_size = surface.width as usize * pixel_size;
        let size = (surface.height as usize)
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(pitch)?.checked_add(offset + row_size))
            .filter(|_| row_size != 0 && row_size <= pitch)
            .ok_or("linear DMA-BUF layout is invalid")?;
        if get_status(fd.as_raw_fd()).is_none_or(|status| (status.st_size as u64) < size as u64) {
            return Err("linear DMA-BUF backing extent is unavailable or smaller than its layout");
        }
        let fd = fd
            .try_clone()
            .map_err(|_| "duplicating linear capture DMA-BUF failed")?;
        let data = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if data == libc::MAP_FAILED {
            return Err("mapping linear capture DMA-BUF failed");
        }
        Ok(Self {
            fd,
            data: NonNull::new(data.cast()).ok_or("mapping linear capture DMA-BUF failed")?,
            size,
            offset,
        })
    }

    /// Passes the rows at the pitch of the surface, the last one without its padding. It fails
    /// if the exporter could have written meanwhile.
    pub fn read<T>(&self, read: impl FnOnce(&[u8]) -> T) -> Result<T, &'static str> {
        if !self.synchronize(0) {
            return Err("synchronizing linear capture DMA-BUF for CPU read failed");
        }
        let data = unsafe { slice::from_raw_parts(self.data.as_ptr(), self.size) };
        let result = read(&data[self.offset..]);
        // DMA_BUF_SYNC_END
        if !self.synchronize(1 << 2) {
            return Err("synchronizing linear capture DMA-BUF after CPU read failed");
        }
        Ok(result)
    }

    /// DMA_BUF_IOCTL_SYNC with DMA_BUF_SYNC_READ
    fn synchronize(&self, flags: u64) -> bool {
        let flags = flags | 1;
        loop {
            let fd = self.fd.as_raw_fd();
            if unsafe { libc::ioctl(fd, libc::_IOW::<u64>(b'b'.into(), 0), &flags) } >= 0 {
                return true;
            }
            if !matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EINTR | libc::EAGAIN)
            ) {
                return false;
            }
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.data.as_ptr().cast(), self.size) };
    }
}

/// Reads the pixels without the padding of rows
pub fn read_pixels(surface: &Surface) -> Result<Vec<u8>, &'static str> {
    if surface.modifier != 0 {
        return Err("capture surface is not a supported linear CPU upload");
    }
    let row_size = surface.width as usize * get_pixel_size(surface.fourcc);
    Mapping::new(surface)?.read(|pixels| {
        pixels
            .chunks(surface.planes[0].pitch as usize)
            .flat_map(|row| &row[..row_size])
            .copied()
            .collect()
    })
}
