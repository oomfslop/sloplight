//! Capture of the video streams that compositors offer through PipeWire

use std::ffi::c_int;
use std::io::Cursor;
use std::mem;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::ptr;
use std::slice;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use pipewire::context::ContextBox;
use pipewire::main_loop::MainLoopRc;
use pipewire::properties::properties;
use pipewire::spa::param::ParamType;
use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pipewire::spa::param::format_utils::parse_format;
use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use pipewire::spa::sys as spa;
use pipewire::spa::utils::{
    Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes,
};
use pipewire::stream::{Stream, StreamBox, StreamFlags, StreamState};
use pipewire::{channel, keys, sys};

use super::portal::Portal;
use super::wayland::{Bound, Client, get_monitors};
use super::{
    Capture, Config, Display, Frames, Geometry, HdrMetadata, Info, Pixels, Plane, Status, Surface,
    SurfaceFrame, create_overshoot_logger, get_now_ns,
};
use crate::linux_display::is_private_output;

/// With the DRM formats of their DMA-BUFs
const FORMATS: [(VideoFormat, [u8; 4]); 7] = [
    (VideoFormat::xBGR_210LE, *b"XB30"),
    (VideoFormat::ARGB_210LE, *b"BA30"),
    (VideoFormat::ABGR_210LE, *b"RA30"),
    (VideoFormat::RGBA_102LE, *b"AB30"),
    (VideoFormat::BGRA_102LE, *b"AR30"),
    (VideoFormat::BGRA, *b"AR24"),
    (VideoFormat::BGRx, *b"XR24"),
];

const TRANSFER_SMPTE2084: u32 = 14;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Depth {
    Any,
    Sdr,
    /// Only what an encoder can take as HDR10
    Hdr10,
}

/// A video stream, and what to ask it for
pub(super) struct Request {
    /// None for the server of the user
    pub(super) remote: Option<OwnedFd>,
    pub(super) node: Option<u32>,
    /// Unlike the node it is never reused
    pub(super) serial: Option<u64>,
    pub(super) geometry: Geometry,
    pub(super) output_name: String,
    pub(super) negotiates_max_rate: bool,
    pub(super) depth: Depth,
    /// Asks Gamescope to scale, which takes some time to settle on this size
    pub(super) scaled_size: Option<(i32, i32)>,
    pub(super) is_gamescope: bool,
}

/// What keeps the stream alive
pub(super) enum Source {
    Portal(Portal),
    Compositor {
        _connection: wayland_client::Connection,
    },
}

struct Frame {
    surface: Surface,
    /// Instead of the surface
    memory: Option<(Box<Pixels>, usize)>,
}

#[derive(Default)]
struct State {
    format: Option<VideoInfoRaw>,
    frame: Option<Frame>,
    spare_pixels: Vec<Box<Pixels>>,
    is_initialized: bool,
    is_dead: bool,
    /// Whether it died while it had frames
    was_streaming: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self, was_streaming: Option<bool>) {
        let mut state = self.lock();
        state.is_dead = true;
        state.was_streaming = was_streaming.unwrap_or(state.was_streaming);
        self.changed.notify_all();
    }
}

fn is_format(pod: &Pod) -> bool {
    parse_format(pod).is_ok_and(|format| format == (MediaType::Video, MediaSubtype::Raw))
}

fn serialize(kind: SpaTypes, id: ParamType, properties: Vec<Property>) -> Vec<u8> {
    let object = Value::Object(Object {
        type_: kind.as_raw(),
        id: id.as_raw(),
        properties,
    });
    PodSerializer::serialize(Cursor::new(Vec::new()), &object)
        .map(|(cursor, _)| cursor.into_inner())
        .unwrap_or_default()
}

fn choose<T: pipewire::spa::pod::CanonicalFixedSizedPod>(choice: ChoiceEnum<T>) -> Choice<T> {
    Choice(ChoiceFlags::empty(), choice)
}

fn build_format(request: &Request, format: VideoFormat, modifiers: &[u64]) -> Vec<u8> {
    let get_id =
        |key: FormatProperties, value: u32| Property::new(key.as_raw(), Value::Id(Id(value)));
    let size = Rectangle {
        width: request.geometry.width as u32,
        height: request.geometry.height as u32,
    };
    let variable_rate = Fraction { num: 0, denom: 1 };
    let mut properties = vec![
        get_id(FormatProperties::MediaType, MediaType::Video.as_raw()),
        get_id(FormatProperties::MediaSubtype, MediaSubtype::Raw.as_raw()),
        get_id(FormatProperties::VideoFormat, format.as_raw()),
        Property::new(
            FormatProperties::VideoSize.as_raw(),
            Value::Choice(ChoiceValue::Rectangle(choose(ChoiceEnum::Range {
                default: size,
                min: Rectangle {
                    width: 1,
                    height: 1,
                },
                max: Rectangle {
                    width: 8192,
                    height: 4096,
                },
            }))),
        ),
    ];
    if request.is_gamescope {
        // Its private SPA_FORMAT_VIDEO_requested_size
        properties.push(Property::new(0x70000, Value::Rectangle(size)));
    }
    properties.push(Property::new(
        FormatProperties::VideoFramerate.as_raw(),
        Value::Fraction(variable_rate),
    ));
    if request.negotiates_max_rate {
        // Prefers an unpaced stream. The range of KWin starts at 1
        properties.push(Property::new(
            FormatProperties::VideoMaxFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(choose(ChoiceEnum::Range {
                default: variable_rate,
                min: variable_rate,
                max: Fraction {
                    num: i32::MAX as u32,
                    denom: 1,
                },
            }))),
        ));
    }
    if format == VideoFormat::xBGR_210LE {
        let primaries = spa::SPA_VIDEO_COLOR_PRIMARIES_BT2020;
        properties.push(get_id(FormatProperties::VideoColorPrimaries, primaries));
        properties.push(get_id(
            FormatProperties::VideoTransferFunction,
            TRANSFER_SMPTE2084,
        ));
        if request.depth == Depth::Hdr10 {
            let (matrix, range) = (
                spa::SPA_VIDEO_COLOR_MATRIX_RGB,
                spa::SPA_VIDEO_COLOR_RANGE_0_255,
            );
            properties.push(get_id(FormatProperties::VideoColorMatrix, matrix));
            properties.push(get_id(FormatProperties::VideoColorRange, range));
        }
    }
    if let Some(&preferred) = modifiers.first() {
        properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(choose(ChoiceEnum::Enum {
                default: preferred as i64,
                alternatives: modifiers.iter().map(|&modifier| modifier as i64).collect(),
            }))),
        });
    }
    serialize(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        properties,
    )
}

/// Every format to offer, the preferred ones first
fn build_formats(request: &Request, dmabufs: &[DmabufFormat]) -> Vec<Vec<u8>> {
    let is_allowed = |format: VideoFormat| match request.depth {
        Depth::Any => true,
        Depth::Sdr => format == VideoFormat::BGRA || format == VideoFormat::BGRx,
        Depth::Hdr10 => format == VideoFormat::xBGR_210LE,
    };
    let dmabufs = (dmabufs.iter())
        .filter(|dmabuf| is_allowed(dmabuf.format))
        .map(|dmabuf| build_format(request, dmabuf.format, &dmabuf.modifiers));
    // The conversion on the CPU assumes 8 bits per color
    let memory = (FORMATS.iter())
        .filter(|(format, _)| request.depth != Depth::Hdr10 && is_allowed(*format))
        .map(|(format, _)| build_format(request, *format, &[]));
    dmabufs.chain(memory).collect()
}

/// Formats to use as parameters
fn as_pods(pods: &[Vec<u8>]) -> Vec<&Pod> {
    pods.iter().filter_map(|pod| Pod::from_bytes(pod)).collect()
}

/// Of the thread of the stream
struct Receiver {
    shared: Arc<Shared>,
    format: Option<VideoInfoRaw>,
    /// The producer gets it back once there is a newer one, as its frame may still be read
    current: *mut sys::pw_buffer,
}

impl Receiver {
    fn change_format(&mut self, stream: &Stream, format: Option<&Pod>) {
        // Its buffers went with the old format
        self.current = ptr::null_mut();
        self.format = None;
        self.shared.lock().frame = None;
        let Some(pod) = format.filter(|pod| is_format(pod)) else {
            return;
        };
        let mut format = VideoInfoRaw::new();
        if format.parse(pod).is_err() {
            return;
        }
        info!("[pipewire] Video format: {}", format.format().as_raw());
        info!(
            "[pipewire] Size: {}x{}",
            format.size().width,
            format.size().height
        );
        info!("[pipewire] Color primaries: {}", format.color_primaries());
        info!(
            "[pipewire] Transfer function: {}",
            format.transfer_function()
        );
        let (rate, max_rate) = (format.framerate(), format.max_framerate());
        if (max_rate.num, max_rate.denom) == (0, 1) {
            info!("[pipewire] Framerate (from compositor): 0/1 (variable rate capture)");
        } else {
            info!(
                "[pipewire] Framerate (from compositor): {}/{}",
                rate.num, rate.denom
            );
            info!(
                "[pipewire] Framerate (from compositor, max): {}/{}",
                max_rate.num, max_rate.denom
            );
        }
        self.format = Some(format);
        self.shared.lock().format = Some(format);

        let has_modifier = pod.as_object().is_ok_and(|object| {
            object
                .find_prop(Id(FormatProperties::VideoModifier.as_raw()))
                .is_some()
        });
        let types = if has_modifier && get_fourcc(format.format()).is_some() {
            info!("[pipewire] using DMA-BUF buffers");
            1 << spa::SPA_DATA_DmaBuf
        } else {
            info!("[pipewire] using memory buffers");
            1 << spa::SPA_DATA_MemPtr | 1 << spa::SPA_DATA_MemFd
        };
        let buffers = [serialize(
            SpaTypes::ObjectParamBuffers,
            ParamType::Buffers,
            vec![Property::new(
                spa::SPA_PARAM_BUFFERS_dataType,
                Value::Int(types),
            )],
        )];
        if let Err(e) = stream.update_params(&mut as_pods(&buffers)) {
            error!("[pipewire] Couldn't choose the buffers: {e}");
        }
    }

    /// Takes a frame out of a buffer, None if it has no valid one
    unsafe fn read_frame(&self, buffer: *mut sys::pw_buffer) -> Option<Frame> {
        let format = self.format?;
        let buffer = unsafe { (*buffer).buffer.as_ref() }?;
        if buffer.n_datas == 0 {
            return None;
        }
        let datas = unsafe { slice::from_raw_parts(buffer.datas, buffer.n_datas as usize) };
        let first = &datas[0];
        let chunk = unsafe { first.chunk.as_ref() }?;
        if chunk.size == 0 || chunk.flags as u32 & spa::SPA_CHUNK_FLAG_CORRUPTED != 0 {
            return None;
        }
        if first.type_ == spa::SPA_DATA_DmaBuf {
            let mut surface = Surface {
                width: format.size().width,
                height: format.size().height,
                fourcc: get_fourcc(format.format())?,
                modifier: format.modifier(),
                ..Surface::default()
            };
            for (plane, data) in surface.planes.iter_mut().zip(datas) {
                let chunk = unsafe { data.chunk.as_ref() }?;
                let fd = c_int::try_from(data.fd).ok().filter(|&fd| fd >= 0)?;
                *plane = Plane {
                    fd: Some(
                        unsafe { BorrowedFd::borrow_raw(fd) }
                            .try_clone_to_owned()
                            .ok()?,
                    ),
                    pitch: chunk.stride as u32,
                    offset: chunk.offset,
                };
            }
            return Some(Frame {
                surface,
                memory: None,
            });
        }
        let (size, offset) = (chunk.size as usize, chunk.offset as usize);
        let row_pitch = usize::try_from(chunk.stride)
            .ok()
            .filter(|&pitch| pitch > 0)?;
        if first.data.is_null()
            || offset.checked_add(size)? > first.maxsize as usize
            || row_pitch.checked_mul(format.size().height as usize)? > size
        {
            return None;
        }
        let mut pixels = self.shared.lock().spare_pixels.pop().unwrap_or_default();
        pixels.0.clear();
        pixels.0.extend_from_slice(unsafe {
            slice::from_raw_parts(first.data.cast::<u8>().add(offset), size)
        });
        Some(Frame {
            surface: Surface::default(),
            memory: Some((pixels, row_pitch)),
        })
    }

    fn receive(&mut self, stream: &Stream) {
        let mut newest = ptr::null_mut();
        loop {
            let buffer = unsafe { stream.dequeue_raw_buffer() };
            if buffer.is_null() {
                break;
            }
            let older = mem::replace(&mut newest, buffer);
            if !older.is_null() {
                unsafe { stream.queue_raw_buffer(older) };
            }
        }
        if newest.is_null() {
            return;
        }
        let Some(frame) = (unsafe { self.read_frame(newest) }) else {
            unsafe { stream.queue_raw_buffer(newest) };
            return;
        };
        let mut state = self.shared.lock();
        if let Some(Frame {
            memory: Some((pixels, _)),
            ..
        }) = state.frame.replace(frame)
        {
            state.spare_pixels.push(pixels);
        }
        drop(state);
        self.shared.changed.notify_all();
        let older = mem::replace(&mut self.current, newest);
        if !older.is_null() {
            unsafe { stream.queue_raw_buffer(older) };
        }
    }

    fn change_state(&self, old: &StreamState, new: &StreamState) {
        debug!("[pipewire] PipeWire stream state: {old:?} -> {new:?}");
        let was_streaming = *old == StreamState::Streaming;
        match new {
            StreamState::Paused if was_streaming => {
                let mut state = self.shared.lock();
                if state.is_initialized {
                    state.frame = None;
                    drop(state);
                    self.shared.end(Some(true));
                }
            }
            StreamState::Error(e) => {
                error!("[pipewire] PipeWire stream error: {e}");
                self.shared.end(Some(was_streaming));
            }
            StreamState::Unconnected => self.shared.end(None),
            _ => {}
        }
    }
}

fn get_fourcc(format: VideoFormat) -> Option<u32> {
    FORMATS
        .iter()
        .find(|(known, _)| *known == format)
        .map(|(_, fourcc)| u32::from_le_bytes(*fourcc))
}

/// Receives frames until told to stop
fn run_stream(
    request: Request,
    dmabufs: &[DmabufFormat],
    shared: Arc<Shared>,
    stop: channel::Receiver<()>,
) -> Result<(), pipewire::Error> {
    let main_loop = MainLoopRc::new(None)?;
    let formats = build_formats(&request, dmabufs);
    let context = ContextBox::new(main_loop.loop_(), None)?;
    let core = match request.remote {
        Some(remote) => context.connect_fd(remote, None),
        None => context.connect(None),
    }?;
    let _core_listener = core
        .add_listener_local()
        .info(|info| {
            info!(
                "[pipewire] Connected to pipewire version {}",
                info.version()
            )
        })
        .error(|id, seq, _, message| {
            info!("[pipewire] Pipewire Error, id:{id} seq:{seq} message: {message}");
        })
        .register();
    let mut properties = properties! {
        *keys::MEDIA_TYPE => "Video",
        *keys::MEDIA_CATEGORY => "Capture",
        *keys::MEDIA_ROLE => "Screen",
    };
    if let Some(serial) = request.serial {
        debug!("[pipewire] Set PW stream target object to serial: {serial}");
        properties.insert("target.object", serial.to_string());
    }
    let stream = StreamBox::new(&core, "Sunshine Video Capture", properties)?;
    let receiver = Receiver {
        shared,
        format: None,
        current: ptr::null_mut(),
    };
    let _listener = stream
        .add_local_listener_with_user_data(receiver)
        .state_changed(|_, receiver, old, new| receiver.change_state(&old, &new))
        .param_changed(|stream, receiver, id, param| {
            if id == ParamType::Format.as_raw() {
                receiver.change_format(stream, param);
            }
        })
        .process(|stream, receiver| receiver.receive(stream))
        .register()?;
    let node = request.node.filter(|_| request.serial.is_none());
    debug!(
        "[pipewire] Connect PW stream - node: {node:?} object serial: {:?}",
        request.serial
    );
    stream.connect(
        Direction::Input,
        node,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut as_pods(&formats),
    )?;
    let quits = main_loop.downgrade();
    let _stop = stop.attach(main_loop.loop_(), move |()| {
        if let Some(main_loop) = quits.upgrade() {
            main_loop.quit();
        }
    });
    main_loop.run();
    Ok(())
}

/// A stream and its thread
struct Connection {
    shared: Arc<Shared>,
    stop: channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Connection {
    fn open(request: Request, dmabufs: Vec<DmabufFormat>) -> Option<Self> {
        let shared = Arc::new(Shared::default());
        let (stop, receiver) = channel::channel();
        let thread = thread::Builder::new()
            .name("pipewire".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    if let Err(e) = run_stream(request, &dmabufs, shared.clone(), receiver) {
                        error!("[pipewire] Failed to connect to the stream: {e}");
                    }
                    shared.end(None);
                }
            })
            .inspect_err(|e| error!("[pipewire] Failed to start a thread: {e}"))
            .ok()?;
        Some(Self {
            shared,
            stop,
            thread: Some(thread),
        })
    }

    /// Waits until the size is known, and the one that was asked for if possible
    fn wait_for_format(
        &self,
        scaled_size: Option<(i32, i32)>,
        settles: Duration,
    ) -> Option<(i32, i32)> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        let (mut size, mut since) = (None, Instant::now());
        loop {
            let state = self.shared.lock();
            if state.is_dead {
                return None;
            }
            let new = get_size(&state);
            drop(state);
            if new != size {
                (size, since) = (new, Instant::now());
            }
            let is_expected =
                size.is_some() && scaled_size.is_none_or(|scaled| size == Some(scaled));
            if is_expected && since.elapsed() >= settles {
                return size;
            }
            if Instant::now() >= deadline {
                if size.is_some() {
                    warn!(
                        "[pipewire] Requested size did not settle; using the compositor's negotiated size."
                    );
                }
                return size;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn get_size(state: &State) -> Option<(i32, i32)> {
    let size = state.format?.size();
    (size.width > 0 && size.height > 0).then_some((size.width as i32, size.height as i32))
}

fn is_hdr(state: &State, depth: Depth) -> bool {
    state.format.is_some_and(|format| {
        let is_exact = format.format() == VideoFormat::xBGR_210LE
            && format.color_matrix() == spa::SPA_VIDEO_COLOR_MATRIX_RGB
            && format.color_range() == spa::SPA_VIDEO_COLOR_RANGE_0_255;
        format.color_primaries() == spa::SPA_VIDEO_COLOR_PRIMARIES_BT2020
            && format.transfer_function() == TRANSFER_SMPTE2084
            && (depth == Depth::Any || (depth == Depth::Hdr10 && is_exact))
    })
}

/// What the encoder can import
pub(super) struct DmabufFormat {
    format: VideoFormat,
    modifiers: Vec<u64>,
}

unsafe extern "C" fn add_dmabuf(
    formats: *mut std::ffi::c_void,
    fourcc: u32,
    modifiers: *const u64,
    count: usize,
) {
    let formats = unsafe { &mut *formats.cast::<Vec<DmabufFormat>>() };
    let format = FORMATS
        .iter()
        .find(|(_, known)| u32::from_le_bytes(*known) == fourcc);
    if let Some(&(format, _)) = format {
        let modifiers = match count {
            0 => Vec::new(),
            _ => unsafe { slice::from_raw_parts(modifiers, count) }.to_vec(),
        };
        formats.push(DmabufFormat { format, modifiers });
    }
}

/// Finds what can be imported from a compositor, None if there is none
fn get_dmabufs(config: &Config, display: Option<&str>) -> Option<Vec<DmabufFormat>> {
    let bound = Bound {
        deadline: Instant::now() + Duration::from_millis(1500),
        is_allowed: &|| true,
    };
    let client = match display {
        Some(name) => {
            Client::<super::wayland::Compositor>::connect(name, Default::default(), Some(&bound))
                .inspect_err(|e| error!("[pipewire] Couldn't connect to {name}: {e}"))
                .ok()?
        }
        None => Client::open_session(None)?,
    };
    let fourccs = FORMATS.map(|(_, fourcc)| u32::from_le_bytes(fourcc));
    let mut formats = Vec::new();
    let is_found = unsafe {
        (config.query_dmabufs)(
            config.context,
            client.connection.backend().display_ptr().cast(),
            fourccs.as_ptr(),
            fourccs.len(),
            (&raw mut formats).cast(),
            add_dmabuf,
        )
    };
    is_found.then_some(formats)
}

/// Fills in the sizes that only the compositor knows
fn complete_geometry(geometry: &mut Geometry, is_gamescope: bool) {
    let Geometry { width, height, .. } = *geometry;
    if is_gamescope {
        // Its one output has nothing to do with those of the session around it
        *geometry = Geometry {
            width,
            height,
            env_width: width,
            env_height: height,
            logical_width: width,
            logical_height: height,
            env_logical_width: width,
            env_logical_height: height,
            ..Geometry::default()
        };
        return;
    }
    *geometry = Geometry {
        offset_x: geometry.offset_x,
        offset_y: geometry.offset_y,
        width,
        height,
        ..Geometry::default()
    };
    for monitor in get_monitors() {
        debug!("[pipewire] Found output: {monitor:?}");
        let logical_size = (monitor.logical_width, monitor.logical_height);
        if geometry.logical_width <= 0
            && (monitor.x, monitor.y) == (geometry.offset_x, geometry.offset_y)
            && [(monitor.width, monitor.height), logical_size].contains(&(width, height))
        {
            (geometry.logical_width, geometry.logical_height) = logical_size;
        }
        geometry.env_width = geometry.env_width.max(monitor.x + monitor.width);
        geometry.env_height = geometry.env_height.max(monitor.y + monitor.height);
        geometry.env_logical_width = geometry.env_logical_width.max(monitor.x + logical_size.0);
        geometry.env_logical_height = geometry.env_logical_height.max(monitor.y + logical_size.1);
    }
    debug!("[pipewire] {geometry:?}");
}

struct PipeWire {
    connection: Connection,
    source: Source,
    size: (i32, i32),
    interval: Duration,
    depth: Depth,
    metadata: HdrMetadata,
}

impl PipeWire {
    /// What to do about a stream that ended
    fn end(&self, was_streaming: bool) -> Status {
        if let Source::Portal(portal) = &self.source {
            if portal.is_closed() {
                warn!("[portalgrab] PipeWire stream stopped by closed portal session.");
                return Status::Error;
            }
            if !was_streaming && Portal::stop_negotiating_max_rate() {
                warn!("[portalgrab] Negotiation failed, will retry without maxFramerate");
                return Status::Reinit;
            }
        }
        warn!("[pipewire] PipeWire stream disconnected. Forcing session reset.");
        Status::Reinit
    }

    fn capture(&self, frames: &Frames) -> Status {
        let shared = &self.connection.shared;
        let (mut state, _) = shared
            .changed
            .wait_timeout_while(shared.lock(), Duration::from_secs(1), |state| {
                state.frame.is_none() && !state.is_dead
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.is_dead {
            let was_streaming = state.was_streaming;
            drop(state);
            return self.end(was_streaming);
        }
        let Some(frame) = state.frame.take() else {
            return Status::Timeout;
        };
        // The encoder needs new surfaces for another size
        if get_size(&state) != Some(self.size)
            || (self.depth == Depth::Hdr10 && !is_hdr(&state, self.depth))
        {
            return Status::Reinit;
        }
        drop(state);
        if !frames.pull() {
            return Status::Interrupted;
        }
        let timestamp_ns = get_now_ns();
        let Some((mut pixels, row_pitch)) = frame.memory else {
            let surface = frame.surface;
            return frames.fill_surface(SurfaceFrame {
                surface,
                timestamp_ns,
                ..SurfaceFrame::default()
            });
        };
        let status = frames.fill_pixels(&mut pixels, row_pitch, timestamp_ns);
        let mut state = shared.lock();
        if state.spare_pixels.len() < 2 {
            state.spare_pixels.push(pixels);
        }
        status
    }
}

impl Capture for PipeWire {
    fn run(&self, frames: &Frames) -> Status {
        let mut overshoot = create_overshoot_logger();
        let mut next = Instant::now();
        loop {
            let late = Instant::now().saturating_duration_since(next);
            next += self.interval * late.as_nanos().div_ceil(self.interval.as_nanos()) as u32;
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
                overshoot.add(next.elapsed());
            }
            let is_captured = match self.capture(frames) {
                Status::Ok => true,
                Status::Timeout => {
                    // Finds out about a shutdown
                    if !frames.pull() {
                        debug!("[pipewire] PipeWire: timeout -> interrupt nudge");
                        return Status::Interrupted;
                    }
                    false
                }
                status => return status,
            };
            if !frames.push(is_captured) {
                return Status::Ok;
            }
        }
    }

    fn is_hdr(&self) -> bool {
        is_hdr(&self.connection.shared.lock(), self.depth)
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        self.is_hdr().then_some(self.metadata)
    }
}

/// The stream only tells how colors are encoded, not what the display can show
fn get_mastering_metadata(is_private: bool, is_gamescope: bool) -> HdrMetadata {
    let generic = HdrMetadata {
        display_primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
        white_point: [15635, 16450],
        max_display_luminance: 4000,
        min_display_luminance: 1,
        ..HdrMetadata::default()
    };
    if is_gamescope {
        // The bounds of the space that it renders to
        return HdrMetadata {
            max_display_luminance: 10000,
            min_display_luminance: 0,
            ..generic
        };
    }
    if is_private {
        // As in the EDID of the private display
        return HdrMetadata {
            max_display_luminance: 1000,
            max_full_frame_luminance: 590,
            ..generic
        };
    }
    generic
}

pub(super) fn open(
    config: &Config,
    wayland_display: Option<&str>,
    connect: impl FnOnce() -> Option<(Request, Source)>,
) -> Option<Display> {
    let interval = config.get_interval()?;
    config.log_rate("pipewire");
    pipewire::init();
    let dmabufs = get_dmabufs(config, wayland_display)?;
    let name = &config.display_name;
    let Some((mut request, source)) = connect() else {
        error!("[pipewire] Could not find display with name: '{name}'");
        return None;
    };
    let Request {
        is_gamescope,
        depth,
        ..
    } = request;
    let mut geometry = request.geometry;
    info!(
        "[pipewire] Streaming display '{name}' offset: {}x{} resolution: {}x{}",
        geometry.offset_x, geometry.offset_y, geometry.width, geometry.height
    );
    let output_name = mem::take(&mut request.output_name);
    let scaled_size = request.scaled_size;
    // Gamescope starts with the size of its output, and then reads what is asked for
    let settles = Duration::from_millis(if is_gamescope { 150 } else { 0 });
    let connection = Connection::open(request, dmabufs)?;
    let Some(size) = connection.wait_for_format(scaled_size, settles) else {
        error!("[pipewire] Stream format negotiation did not complete.");
        return None;
    };
    if size != (geometry.width, geometry.height) {
        info!(
            "[pipewire] Using negotiated Resolution: {}x{}",
            size.0, size.1
        );
        (geometry.width, geometry.height) = size;
    }
    complete_geometry(&mut geometry, is_gamescope);
    connection.shared.lock().is_initialized = true;
    Some(Display {
        info: Info {
            geometry,
            output_name: std::ffi::CString::new(output_name).unwrap_or_default(),
            ..Info::default()
        },
        source: Box::new(PipeWire {
            connection,
            source,
            size,
            interval,
            depth,
            metadata: get_mastering_metadata(is_private_output(name), is_gamescope),
        }),
    })
}
