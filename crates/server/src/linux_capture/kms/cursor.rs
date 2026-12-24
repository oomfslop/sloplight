//! The cursor plane of a CRTC

use std::io;
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::ptr::{self, NonNull};
use std::slice;

use log::{debug, error};

use super::super::Cursor;
use super::card::{Card, Framebuffer, MODIFIER_INVALID};

#[derive(Default)]
pub(super) struct CursorPlane {
    /// None if there is nothing to capture it from
    id: Option<u32>,
    cursor: Cursor,
    is_visible: bool,
    /// The framebuffer and its Q16.16 rectangle that the pixels are from
    source: (u32, [u64; 4]),
}

struct Mapping(NonNull<u8>, usize);

impl Mapping {
    fn new(fd: RawFd, offset: u64, length: usize) -> io::Result<Self> {
        let protection = libc::PROT_READ;
        let offset = offset as libc::off_t;
        let data = unsafe {
            libc::mmap(
                ptr::null_mut(),
                length,
                protection,
                libc::MAP_SHARED,
                fd,
                offset,
            )
        };
        if data == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        NonNull::new(data.cast())
            .map(|data| Self(data, length))
            .ok_or(io::ErrorKind::Other.into())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0.as_ptr().cast(), self.1) };
    }
}

fn read_pixels(
    card: &Card,
    framebuffer: &Framebuffer,
    [x, y, width, height]: [usize; 4],
) -> io::Result<Vec<u8>> {
    let buffer = card.export(framebuffer.handles[0])?;
    let row_pitch = framebuffer.pitches[0] as usize;
    let length = row_pitch * framebuffer.height as usize;
    let mapping = match Mapping::new(buffer.as_raw_fd(), framebuffer.offsets[0].into(), length) {
        // NVIDIA GPUs only map it as a dumb buffer
        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
            let handle = framebuffer.handles[0];
            let map = drm_ffi::mode::dumbbuffer::map(card.file.as_fd(), handle, 0, 0)?;
            Mapping::new(card.file.as_raw_fd(), map.offset, length)?
        }
        mapping => mapping?,
    };
    let sync = |flags: u64| {
        // DMA_BUF_IOCTL_SYNC with DMA_BUF_SYNC_READ
        let flags = flags | 1;
        while unsafe {
            libc::ioctl(
                buffer.as_raw_fd(),
                libc::_IOW::<u64>(b'b'.into(), 0),
                &flags,
            )
        } < 0
            && matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EINTR | libc::EAGAIN)
            )
        {}
    };
    sync(0);
    let data = unsafe { slice::from_raw_parts(mapping.0.as_ptr(), length) };
    let pixels = data
        .chunks_exact(row_pitch)
        .skip(y)
        .take(height)
        .flat_map(|row| &row[x * 4..(x + width) * 4])
        .copied()
        .collect();
    sync(1 << 2);
    Ok(pixels)
}

impl CursorPlane {
    pub(super) fn new(id: Option<u32>) -> Self {
        Self {
            id,
            ..Self::default()
        }
    }

    pub(super) fn get_visible(&self) -> Option<&Cursor> {
        self.is_visible.then_some(&self.cursor)
    }

    pub(super) fn update(&mut self, card: &Card) {
        let Some(id) = self.id else {
            return;
        };
        let was_visible = self.is_visible;
        let Ok(plane) = card.get_plane(id) else {
            self.is_visible = false;
            return;
        };
        let properties = card.get_plane_properties(id);
        let get_all = |names: [&str; 4]| {
            let values = names.map(|name| properties.get(name));
            values
                .iter()
                .all(Option::is_some)
                .then(|| values.map(Option::unwrap_or_default))
        };
        self.is_visible = false;
        let Some([x, y, width, height]) = get_all(["CRTC_X", "CRTC_Y", "CRTC_W", "CRTC_H"]) else {
            error!("Cursor plane is missing required plane CRTC properties!");
            error!("Atomic mode-setting must be enabled to capture the cursor!");
            self.id = None;
            return;
        };
        let Some(source) = get_all(["SRC_X", "SRC_Y", "SRC_W", "SRC_H"]) else {
            error!("Cursor plane is missing required plane SRC properties!");
            error!("Atomic mode-setting must be enabled to capture the cursor!");
            self.id = None;
            return;
        };
        (self.cursor.x, self.cursor.y) = (x as i32, y as i32);
        (self.cursor.width, self.cursor.height) = (width as u32, height as u32);

        if plane.fb_id == 0 {
            self.source.0 = 0;
            return;
        }
        // Assumes that a change of the cursor changes a property of its plane
        if self.source == (plane.fb_id, source) {
            self.is_visible = was_visible;
            return;
        }
        debug!("Refreshing cursor image after its framebuffer or source changed");
        self.source.0 = 0;
        // Without one the cursor isn't visible
        let Some(framebuffer) = card
            .get_framebuffer(&plane)
            .ok()
            .filter(|framebuffer| framebuffer.handles[0] != 0)
        else {
            return;
        };
        if framebuffer.fourcc != u32::from_le_bytes(*b"AR24") {
            error!(
                "Unsupported non-ARGB8888 cursor format: {}",
                framebuffer.fourcc
            );
            self.id = None;
            return;
        }
        if framebuffer.modifier != 0 && framebuffer.modifier != MODIFIER_INVALID {
            error!(
                "Unsupported non-linear cursor modifier: {}",
                framebuffer.modifier
            );
            self.id = None;
            return;
        }
        let area = source.map(|value| (value >> 16) as usize);
        let (right, bottom) = (area[0] + area[2], area[1] + area[3]);
        let (width, height) = (framebuffer.width as usize, framebuffer.height as usize);
        if right > width || bottom > height || width * 4 > framebuffer.pitches[0] as usize {
            error!("Illegal source size: [{right},{bottom}] > [{width},{height}]");
            return;
        }
        match read_pixels(card, &framebuffer, area) {
            Ok(pixels) => {
                self.cursor.pixels = pixels;
                self.cursor.source_width = area[2] as u32;
                self.cursor.source_height = area[3] as u32;
                self.cursor.serial += 1;
                self.source = (plane.fb_id, source);
                self.is_visible = true;
            }
            Err(e) => error!("Failed to map cursor FB: {e}"),
        }
    }
}
