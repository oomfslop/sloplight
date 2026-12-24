use std::error::Error;
use std::io;
use std::ptr::{self, NonNull};
use std::slice;
use std::time::{Duration, Instant};

use log::{error, info, warn};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use super::{
    Bitmap, Capture, Config, Display, Frames, Geometry, Info, Pixels, Status, blend_cursor,
    get_now_ns, run_at_rate,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The server's copy of the captured area
struct Segment {
    id: shm::Seg,
    data: NonNull<u8>,
    size: usize,
}

unsafe impl Send for Segment {}
unsafe impl Sync for Segment {}

impl Segment {
    fn new(connection: &RustConnection, size: usize) -> Result<Self> {
        if connection
            .extension_information(shm::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Err("Missing SHM extension".into());
        }
        let id = connection.generate_id()?;
        let shared = unsafe { libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o777) };
        if shared == -1 {
            return Err(format!("shmget failed: {}", io::Error::last_os_error()).into());
        }
        let data = unsafe { libc::shmat(shared, ptr::null(), 0) };
        let error = io::Error::last_os_error();
        let attached = (|| {
            if data as isize == -1 {
                return Err(format!("shmat failed: {error}").into());
            }
            let segment = Self {
                id,
                data: NonNull::new(data.cast()).ok_or("shmat failed")?,
                size,
            };
            connection.shm_attach(id, shared as u32, false)?.check()?;
            Ok(segment)
        })();
        // The segment lives until both sides have detached
        unsafe { libc::shmctl(shared, libc::IPC_RMID, ptr::null_mut()) };
        attached
    }

    fn get_pixels(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.data.as_ptr(), self.size) }
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        unsafe { libc::shmdt(self.data.as_ptr().cast()) };
    }
}

struct X11 {
    connection: RustConnection,
    root: Window,
    geometry: Geometry,
    interval: Duration,
    segment: Option<Segment>,
}

impl X11 {
    fn blend_cursor(&self, pixels: &mut [u8]) -> Result<()> {
        let cursor = self.connection.xfixes_get_cursor_image()?.reply()?;
        let cursor_pixels: Vec<u8> = cursor
            .cursor_image
            .iter()
            .flat_map(|pixel| pixel.to_ne_bytes())
            .collect();
        blend_cursor(
            &mut Bitmap {
                pixels,
                width: self.geometry.width as usize,
                height: self.geometry.height as usize,
                row_pitch: self.geometry.width as usize * 4,
            },
            &Bitmap {
                pixels: &cursor_pixels,
                width: usize::from(cursor.width),
                height: usize::from(cursor.height),
                row_pitch: usize::from(cursor.width) * 4,
            },
            i32::from(cursor.x) - i32::from(cursor.xhot) - self.geometry.offset_x,
            i32::from(cursor.y) - i32::from(cursor.yhot) - self.geometry.offset_y,
        );
        Ok(())
    }

    fn capture(&self, pixels: &mut Vec<u8>) -> Result<()> {
        let Geometry {
            offset_x,
            offset_y,
            width,
            height,
            ..
        } = self.geometry;
        let (x, y, width, height) = (
            offset_x as i16,
            offset_y as i16,
            width as u16,
            height as u16,
        );
        match &self.segment {
            Some(segment) => {
                self.connection
                    .shm_get_image(
                        self.root,
                        x,
                        y,
                        width,
                        height,
                        !0,
                        ImageFormat::Z_PIXMAP.into(),
                        segment.id,
                        0,
                    )?
                    .reply()?;
                pixels.clear();
                pixels.extend_from_slice(segment.get_pixels());
            }
            None => {
                *pixels = self
                    .connection
                    .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, width, height, !0)?
                    .reply()?
                    .data;
            }
        }
        Ok(())
    }
}

impl Capture for X11 {
    fn run(&self, frames: &Frames) -> Status {
        let mut pixels = Box::<Pixels>::default();
        let mut refreshed = None::<Instant>;
        run_at_rate(self.interval, frames, || {
            // A round trip per frame is only worth it without shared memory
            if self.segment.is_none()
                || refreshed.is_none_or(|refreshed| refreshed.elapsed() >= Duration::from_secs(2))
            {
                let size = self
                    .connection
                    .get_geometry(self.root)
                    .map(|cookie| cookie.reply());
                let Ok(Ok(size)) = size else {
                    error!("Couldn't get the size of the X screen");
                    return Status::Reinit;
                };
                if (i32::from(size.width), i32::from(size.height))
                    != (self.geometry.env_width, self.geometry.env_height)
                {
                    warn!("X dimensions changed, request reinit");
                    return Status::Reinit;
                }
                refreshed = Some(Instant::now());
            }
            let timestamp_ns = get_now_ns();
            if let Err(e) = self.capture(&mut pixels.0) {
                error!("Could not get image reply: {e}");
                return Status::Reinit;
            }
            if frames.has_cursor()
                && let Err(e) = self.blend_cursor(&mut pixels.0)
            {
                error!("Couldn't get cursor from XFixesGetCursorImage: {e}");
            }
            if !frames.pull() {
                return Status::Interrupted;
            }
            frames.fill_pixels(&mut pixels, self.geometry.width as usize * 4, timestamp_ns)
        })
    }
}

fn get_outputs(
    connection: &RustConnection,
    root: Window,
) -> Result<Vec<randr::GetOutputInfoReply>> {
    connection.randr_query_version(1, 5)?.reply()?;
    let resources = connection.randr_get_screen_resources(root)?.reply()?;
    Ok(resources
        .outputs
        .iter()
        .filter_map(|&output| {
            connection
                .randr_get_output_info(output, resources.config_timestamp)
                .ok()?
                .reply()
                .ok()
        })
        .collect())
}

pub(super) fn get_names() -> Vec<String> {
    info!("Detecting displays");
    let Ok((connection, screen)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let outputs = match get_outputs(&connection, connection.setup().roots[screen].root) {
        Ok(outputs) => outputs,
        Err(e) => {
            error!("Couldn't get the X11 outputs: {e}");
            return Vec::new();
        }
    };
    for (id, output) in outputs.iter().enumerate() {
        let name = String::from_utf8_lossy(&output.name);
        let is_connected = output.connection == randr::Connection::CONNECTED;
        info!("Detected display: {name} (id: {id}){name} connected: {is_connected}");
    }
    (0..outputs.len()).map(|id| id.to_string()).collect()
}

fn connect(config: &Config) -> Result<X11> {
    let (connection, screen) =
        x11rb::connect(None).map_err(|e| format!("Could not open X11 display: {e}"))?;
    let screen = &connection.setup().roots[screen];
    let (root, depth) = (screen.root, screen.root_depth);
    let formats = &connection.setup().pixmap_formats;
    if !formats
        .iter()
        .any(|format| format.depth == depth && format.bits_per_pixel == 32)
    {
        return Err(format!("Can't capture an X screen with a depth of {depth}").into());
    }
    connection.xfixes_query_version(5, 0)?.reply()?;
    let size = connection.get_geometry(root)?.reply()?;
    let mut geometry = Geometry {
        env_width: size.width.into(),
        env_height: size.height.into(),
        width: size.width.into(),
        height: size.height.into(),
        ..Geometry::default()
    };

    if !config.display_name.is_empty() {
        let name = &config.display_name;
        info!("Configuring selected display ({name}) to stream");
        let outputs = get_outputs(&connection, root)?;
        let output = name
            .parse()
            .ok()
            .and_then(|id: usize| outputs.get(id))
            .ok_or_else(|| {
                let count = outputs.len();
                format!(
                    "Could not stream display number [{name}], there are only [{count}] displays."
                )
            })?;
        if output.crtc == x11rb::NONE {
            warn!(
                "Couldn't get requested display info, defaulting to recording entire virtual desktop"
            );
        } else {
            let crtc = connection
                .randr_get_crtc_info(output.crtc, output.timestamp)?
                .reply()?;
            info!(
                "Streaming display: {} with res {}x{} offset by {}x{}",
                String::from_utf8_lossy(&output.name),
                crtc.width,
                crtc.height,
                crtc.x,
                crtc.y
            );
            geometry.width = crtc.width.into();
            geometry.height = crtc.height.into();
            geometry.offset_x = crtc.x.into();
            geometry.offset_y = crtc.y.into();
        }
    }

    let segment = Segment::new(&connection, (geometry.width * geometry.height * 4) as usize)
        .inspect_err(|e| error!("Capturing without shared memory: {e}"))
        .ok();
    Ok(X11 {
        connection,
        root,
        geometry,
        interval: config.get_interval().ok_or("Invalid capture rate")?,
        segment,
    })
}

pub(super) fn open(config: &Config) -> Option<Display> {
    let source = connect(config).inspect_err(|e| error!("{e}")).ok()?;
    Some(Display {
        info: Info {
            geometry: source.geometry,
            ..Info::default()
        },
        source: Box::new(source),
    })
}
