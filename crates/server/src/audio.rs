use std::collections::VecDeque;
use std::ffi::{CStr, c_int, c_void};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::{ptr, slice, thread};

use log::{error, info, warn};
use opusic_sys::{
    OPUS_APPLICATION_RESTRICTED_LOWDELAY, OPUS_SET_BITRATE_REQUEST, OPUS_SET_VBR_REQUEST,
    OpusMSEncoder, opus_multistream_encode_float, opus_multistream_encoder_create,
    opus_multistream_encoder_ctl, opus_multistream_encoder_destroy, opus_strerror,
};

use crate::http::RawStr;
use crate::stream::Session;

const SAMPLE_RATE: c_int = 48000;
const RETAIN_FOR_APP: bool = cfg!(not(target_os = "macos"));
const MAX_QUEUED_FRAMES: usize = 30;

pub struct StreamConfig {
    pub channels: c_int,
    pub streams: c_int,
    pub coupled_streams: c_int,
    bitrate: c_int,
}

/// Stereo, 5.1 and 7.1, each in normal then high quality
pub const STREAM_CONFIGS: [StreamConfig; 6] = [
    StreamConfig {
        channels: 2,
        streams: 1,
        coupled_streams: 1,
        bitrate: 96000,
    },
    StreamConfig {
        channels: 2,
        streams: 1,
        coupled_streams: 1,
        bitrate: 512000,
    },
    StreamConfig {
        channels: 6,
        streams: 4,
        coupled_streams: 2,
        bitrate: 256000,
    },
    StreamConfig {
        channels: 6,
        streams: 6,
        coupled_streams: 0,
        bitrate: 1536000,
    },
    StreamConfig {
        channels: 8,
        streams: 5,
        coupled_streams: 3,
        bitrate: 450000,
    },
    StreamConfig {
        channels: 8,
        streams: 8,
        coupled_streams: 0,
        bitrate: 2048000,
    },
];

/// Front left, front right, center, LFE, back left, back right, side left, side right
pub const MAPPING: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

#[repr(C)]
pub struct Platform {
    create_control: unsafe extern "C" fn() -> *mut c_void,
    free_control: unsafe extern "C" fn(control: *mut c_void),
    sink_info: unsafe extern "C" fn(
        control: *mut c_void,
        context: *mut c_void,
        add: unsafe extern "C" fn(context: *mut c_void, sink: RawStr),
    ) -> bool,
    set_sink: unsafe extern "C" fn(control: *mut c_void, sink: RawStr, capture_only: bool) -> c_int,
    restore_sink: unsafe extern "C" fn(control: *mut c_void, sink: RawStr),
    open_microphone: unsafe extern "C" fn(
        control: *mut c_void,
        mapping: *const u8,
        channels: c_int,
        sample_rate: u32,
        frame_size: u32,
        continuous: bool,
        host_audio: bool,
    ) -> *mut c_void,
    /// platf::capture_e: 0 ok, 1 reinit, 2 timeout, else stop
    sample: unsafe extern "C" fn(microphone: *mut c_void, samples: *mut *const f32) -> c_int,
    free_microphone: unsafe extern "C" fn(microphone: *mut c_void),
    app_active: unsafe extern "C" fn() -> bool,
    raise_thread_priority: unsafe extern "C" fn(critical: bool),
    open_dolby: unsafe extern "C" fn(eac3: bool, bitrate: i64, channels: c_int) -> *mut c_void,
    encode_dolby: unsafe extern "C" fn(
        encoder: *mut c_void,
        samples: *const f32,
        count: usize,
        packet: *mut u8,
        capacity: usize,
    ) -> c_int,
    free_dolby: unsafe extern "C" fn(encoder: *mut c_void),
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_audio_init was not called")
}

pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

fn is_app_active() -> bool {
    unsafe { (platform().app_active)() }
}

#[repr(C)]
pub struct RawConfig {
    channels: c_int,
    packet_duration: c_int,
    high_quality: bool,
    host_audio: bool,
    continuous: bool,
    custom_streams: c_int,
    custom_coupled_streams: c_int,
    custom_mapping: [u8; 8],
    /// audio::dolby_codec_e: 0 Opus, 1 AC-3, 2 E-AC-3
    codec: c_int,
    dolby_bitrate_kbps: c_int,
}

#[repr(C)]
pub struct RawSettings {
    stream: bool,
    sink: RawStr,
    virtual_sink: RawStr,
    sink_capture_only: bool,
}

struct Control(*mut c_void);

unsafe impl Send for Control {}
unsafe impl Sync for Control {}

impl Drop for Control {
    fn drop(&mut self) {
        unsafe { (platform().free_control)(self.0) };
    }
}

struct Context {
    control: Option<Control>,
    /// The host sink, then the virtual stereo, 5.1 and 7.1 sinks if there are any
    sinks: Vec<String>,
    assigned: AtomicBool,
    restore: OnceLock<String>,
}

impl Context {
    fn restore(&self) {
        if let (Some(control), Some(sink)) = (&self.control, self.restore.get()) {
            unsafe { (platform().restore_sink)(control.0, sink.as_str().into()) };
        }
    }
}

struct Lifecycle {
    retained: Option<Arc<Context>>,
    terminal_pending: bool,
    handoff_pending: bool,
    restoring: bool,
}

static SHARED: Mutex<Option<Arc<Context>>> = Mutex::new(None);
static LIFECYCLE: Mutex<Lifecycle> = Mutex::new(Lifecycle {
    retained: None,
    terminal_pending: false,
    handoff_pending: false,
    restoring: false,
});
static RESTORED: Condvar = Condvar::new();

pub struct Hold(ManuallyDrop<Arc<Context>>);

impl Drop for Hold {
    fn drop(&mut self) {
        let mut shared = SHARED.lock().unwrap();
        if Arc::strong_count(&self.0) == 2 && shared.take().is_some() {
            release_context(&self.0);
        }
        unsafe { ManuallyDrop::drop(&mut self.0) };
    }
}

fn acquire_context() -> Hold {
    let mut shared = SHARED.lock().unwrap();
    Hold(ManuallyDrop::new(
        shared.get_or_insert_with(create_context).clone(),
    ))
}

fn create_context() -> Arc<Context> {
    if RETAIN_FOR_APP {
        let app_active = is_app_active();
        let mut lifecycle = RESTORED
            .wait_while(LIFECYCLE.lock().unwrap(), |lifecycle| lifecycle.restoring)
            .unwrap();
        if app_active
            && !lifecycle.terminal_pending
            && let Some(context) = lifecycle.retained.take()
        {
            info!("Audio retained for resumable app; reclaimed on reconnect.");
            return context;
        }
    }
    let mut sinks = Vec::<String>::new();
    unsafe extern "C" fn add(context: *mut c_void, sink: RawStr) {
        let sinks = unsafe { &mut *context.cast::<Vec<String>>() };
        sinks.push(String::from_utf8_lossy(unsafe { sink.as_bytes() }).into_owned());
    }
    let control = Some(Control(unsafe { (platform().create_control)() }))
        .filter(|control| !control.0.is_null())
        .filter(|control| unsafe {
            (platform().sink_info)(control.0, (&raw mut sinks).cast(), add)
        });
    if control.is_none() {
        warn!("There will be no audio");
    }
    Arc::new(Context {
        control,
        sinks,
        assigned: AtomicBool::new(false),
        restore: OnceLock::new(),
    })
}

fn release_context(context: &Arc<Context>) {
    if context.restore.get().is_none() {
        return;
    }
    if RETAIN_FOR_APP && is_app_active() {
        let mut lifecycle = LIFECYCLE.lock().unwrap();
        if !lifecycle.terminal_pending && lifecycle.retained.is_none() {
            lifecycle.retained = Some(context.clone());
            info!("Audio retained for resumable app after final transport owner ended.");
            return;
        }
    }
    info!("Restoring audio state after terminal app end.");
    context.restore();
}

pub fn hold_for_display_change() -> Option<Hold> {
    Some(acquire_context()).filter(|hold| hold.0.control.is_some())
}

pub fn handle_app_start() {
    if RETAIN_FOR_APP {
        RESTORED
            .wait_while(LIFECYCLE.lock().unwrap(), |lifecycle| lifecycle.restoring)
            .unwrap()
            .handoff_pending = true;
    }
}

pub fn handle_app_termination() {
    if !RETAIN_FOR_APP {
        return;
    }
    let retained = {
        let mut lifecycle = LIFECYCLE.lock().unwrap();
        lifecycle.terminal_pending = true;
        lifecycle.handoff_pending = false;
        if lifecycle.restoring {
            return;
        }
        let retained = lifecycle.retained.take();
        lifecycle.restoring = retained.is_some();
        retained
    };
    let Some(context) = retained else {
        return;
    };
    info!("Restoring retained audio state after terminal app end.");
    context.restore();
    drop(context);
    LIFECYCLE.lock().unwrap().restoring = false;
    RESTORED.notify_all();
}

struct Microphone(*mut c_void);

impl Drop for Microphone {
    fn drop(&mut self) {
        unsafe { (platform().free_microphone)(self.0) };
    }
}

#[derive(Default)]
struct Frames {
    queue: Mutex<(VecDeque<Vec<f32>>, bool)>,
    ready: Condvar,
}

impl Frames {
    fn push(&self, frame: Vec<f32>) {
        let mut queue = self.queue.lock().unwrap();
        let (frames, stopped) = &mut *queue;
        if *stopped {
            return;
        }
        if frames.len() == MAX_QUEUED_FRAMES {
            frames.clear();
        }
        frames.push_back(frame);
        self.ready.notify_one();
    }

    fn pop(&self) -> Option<Vec<f32>> {
        let mut queue = self
            .ready
            .wait_while(self.queue.lock().unwrap(), |(frames, stopped)| {
                frames.is_empty() && !*stopped
            })
            .unwrap();
        let (frames, stopped) = &mut *queue;
        if *stopped { None } else { frames.pop_front() }
    }

    fn stop(&self) {
        self.queue.lock().unwrap().1 = true;
        self.ready.notify_all();
    }
}

enum Encoder {
    Opus(*mut OpusMSEncoder),
    Dolby(*mut c_void),
}

impl Encoder {
    fn encode(&mut self, frame: &[f32], frame_size: c_int, packet: &mut [u8]) -> Option<usize> {
        let length = match *self {
            Encoder::Opus(encoder) => {
                let length = unsafe {
                    opus_multistream_encode_float(
                        encoder,
                        frame.as_ptr(),
                        frame_size,
                        packet.as_mut_ptr(),
                        1400,
                    )
                };
                if length < 0 {
                    let message = unsafe { CStr::from_ptr(opus_strerror(length)) };
                    error!("Couldn't encode audio: {}", message.to_string_lossy());
                }
                length
            }
            Encoder::Dolby(encoder) => unsafe {
                (platform().encode_dolby)(
                    encoder,
                    frame.as_ptr(),
                    frame.len(),
                    packet.as_mut_ptr(),
                    packet.len(),
                )
            },
        };
        usize::try_from(length).ok()
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        match *self {
            Encoder::Opus(encoder) => unsafe { opus_multistream_encoder_destroy(encoder) },
            Encoder::Dolby(encoder) => unsafe { (platform().free_dolby)(encoder) },
        }
    }
}

struct Layout {
    channels: c_int,
    streams: c_int,
    coupled_streams: c_int,
    mapping: [u8; 8],
    bitrate: c_int,
    frame_size: c_int,
}

fn open_encoder(config: &RawConfig, layout: &Layout) -> Option<Encoder> {
    if config.codec != 0 {
        let eac3 = config.codec == 2;
        let name = if eac3 { "E-AC-3" } else { "AC-3" };
        let kbps = config.dolby_bitrate_kbps;
        let encoder = if kbps > 0 {
            unsafe { (platform().open_dolby)(eac3, i64::from(kbps) * 1000, config.channels) }
        } else {
            ptr::null_mut()
        };
        if encoder.is_null() {
            error!("Couldn't initialize the linked FFmpeg {name} encoder");
            return None;
        }
        info!(
            "{name} initialized: {} channels, 48 kHz, {kbps} kbit/s",
            config.channels
        );
        return Some(Encoder::Dolby(encoder));
    }
    let mut status = 0;
    let encoder = unsafe {
        opus_multistream_encoder_create(
            SAMPLE_RATE,
            layout.channels,
            layout.streams,
            layout.coupled_streams,
            layout.mapping.as_ptr(),
            OPUS_APPLICATION_RESTRICTED_LOWDELAY,
            &mut status,
        )
    };
    if encoder.is_null() {
        let message = unsafe { CStr::from_ptr(opus_strerror(status)) };
        error!("Couldn't initialize Opus: {}", message.to_string_lossy());
        return None;
    }
    unsafe {
        opus_multistream_encoder_ctl(encoder, OPUS_SET_BITRATE_REQUEST, layout.bitrate);
        opus_multistream_encoder_ctl(encoder, OPUS_SET_VBR_REQUEST, 0);
    }
    info!(
        "Opus initialized: {} kHz, {} channels, {} kbps (total), LOWDELAY",
        SAMPLE_RATE / 1000,
        layout.channels,
        layout.bitrate / 1000
    );
    Some(Encoder::Opus(encoder))
}

fn encode(session: &Session, config: &RawConfig, layout: &Layout, frames: &Frames) {
    unsafe { (platform().raise_thread_priority)(false) };
    let Some(mut encoder) = open_encoder(config, layout) else {
        frames.stop();
        return;
    };
    // The largest 640 kbit/s AC-3 frame fits
    let mut packet = [0u8; 4096];
    while let Some(frame) = frames.pop() {
        let Some(length) = encoder.encode(&frame, layout.frame_size, &mut packet) else {
            frames.stop();
            return;
        };
        if !session.send_audio(&packet[..length]) {
            error!("Couldn't encode audio packet");
            frames.stop();
            return;
        }
    }
}

pub fn capture(
    session: &Session,
    config: &RawConfig,
    settings: &RawSettings,
    wait_shutdown: impl Fn(i64) -> bool,
) {
    if !settings.stream {
        wait_shutdown(-1);
        return;
    }
    let table = &STREAM_CONFIGS[match config.channels {
        6 => 2,
        8 => 4,
        _ => 0,
    } + usize::from(config.high_quality)];
    let (channels, streams, coupled_streams, mapping) = if config.custom_streams != 0 {
        (
            config.channels,
            config.custom_streams,
            config.custom_coupled_streams,
            config.custom_mapping,
        )
    } else {
        (
            table.channels,
            table.streams,
            table.coupled_streams,
            MAPPING,
        )
    };
    let layout = Layout {
        channels,
        streams,
        coupled_streams,
        mapping,
        bitrate: table.bitrate,
        frame_size: config.packet_duration * SAMPLE_RATE / 1000,
    };

    let context = acquire_context();
    if RETAIN_FOR_APP {
        let mut lifecycle = LIFECYCLE.lock().unwrap();
        if lifecycle.handoff_pending {
            lifecycle.terminal_pending = false;
            lifecycle.handoff_pending = false;
        }
    }

    let open_microphone = |control: &Control| {
        let microphone = unsafe {
            (platform().open_microphone)(
                control.0,
                layout.mapping.as_ptr(),
                layout.channels,
                SAMPLE_RATE as u32,
                layout.frame_size as u32,
                config.continuous,
                config.host_audio,
            )
        };
        Some(Microphone(microphone)).filter(|microphone| !microphone.0.is_null())
    };
    let microphone = context.0.control.as_ref().and_then(|control| {
        let configured = String::from_utf8_lossy(unsafe { settings.sink.as_bytes() });
        let virtual_sink = String::from_utf8_lossy(unsafe { settings.virtual_sink.as_bytes() });
        let managed = !virtual_sink.is_empty();
        let preferred = if managed { &virtual_sink } else { &configured };
        let host = &context.0.sinks[0];
        let mut sink = if preferred.is_empty() {
            host.as_str()
        } else {
            preferred
        };
        if !config.host_audio || managed || sink.is_empty() {
            let index = match layout.channels {
                2 => 1,
                6 => 2,
                8 => 3,
                _ => usize::MAX,
            };
            if let Some(virtual_sink) = context.0.sinks.get(index) {
                sink = virtual_sink;
            }
        }
        if !context.0.assigned.swap(true, Ordering::Acquire) {
            let capture_only = cfg!(windows)
                && settings.sink_capture_only
                && !configured.is_empty()
                && !managed
                && sink == configured;
            let status = if capture_only {
                unsafe { (platform().set_sink)(control.0, sink.into(), true) }
            } else if sink != host {
                let restore = if host.is_empty() {
                    &configured
                } else {
                    host.as_str()
                };
                let _ = context.0.restore.set(restore.to_owned());
                unsafe { (platform().set_sink)(control.0, sink.into(), false) }
            } else {
                0
            };
            if status != 0 {
                return None;
            }
        }
        open_microphone(control)
    });
    let Some(microphone) = microphone else {
        error!("Unable to initialize audio capture. The stream will not have audio.");
        wait_shutdown(-1);
        return;
    };
    let control = context.0.control.as_ref().unwrap();

    unsafe { (platform().raise_thread_priority)(true) };
    let frames = Frames::default();
    let samples_per_frame = (layout.frame_size * layout.channels) as usize;
    let mut microphone = Some(microphone);
    thread::scope(|scope| {
        if let Err(e) = thread::Builder::new()
            .name("audio::encode".into())
            .spawn_scoped(scope, || encode(session, config, &layout, &frames))
        {
            error!("Couldn't start audio encoding: {e}");
            return;
        }
        while !wait_shutdown(0) {
            let Some(current) = &microphone else {
                break;
            };
            let mut samples = ptr::null();
            match unsafe { (platform().sample)(current.0, &mut samples) } {
                0 => frames
                    .push(unsafe { slice::from_raw_parts(samples, samples_per_frame) }.to_vec()),
                1 => {
                    info!("Reinitializing audio capture");
                    drop(microphone.take());
                    loop {
                        microphone = open_microphone(control);
                        if microphone.is_some() {
                            break;
                        }
                        warn!("Couldn't re-initialize audio input");
                        if wait_shutdown(5000) {
                            break;
                        }
                    }
                }
                2 => {}
                _ => break,
            }
        }
        frames.stop();
    });
    wait_shutdown(-1);
    drop(microphone);
}
