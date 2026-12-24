//! The control stream's side of the sessions: what clients send, and the controller feedback, HDR
//! mode and host cursor they get

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use log::{debug, error, info, trace, warn};
use parking_lot::Mutex;

use super::platform::{RawCursor, RawFeedback, platform};
use super::haptics::Gain;
#[cfg(windows)]
use super::RUNNING;
use super::Session;
use crate::remote_session::Role;
use crate::rtsp::launches;
use crate::stream::{self, Event, Handler, Stream};
use crate::{process, settings};

const GAMEPADS: usize = 16;
const FEATURE_HAPTICS_PCM: i32 = 0x04;
const FEATURE_SPEAKER_PCM: i32 = 0x08;

#[derive(Default)]
pub struct State {
    connected: bool,
    gains: [Gain; GAMEPADS],
    warned_about_haptics: bool,
    /// Whether a success and a failure were logged for each controller
    logged_haptics: [[bool; 2]; GAMEPADS],
    logged_vigem: [[bool; 2]; GAMEPADS],
    cursor_serial: u64,
    /// The client's cached image IDs, most recent first
    cursor_images: Vec<u64>,
}

struct Cursor {
    is_visible: bool,
    position: [i32; 4],
    image_id: u64,
    system_cursor: i32,
    hotspot: [i32; 2],
    width: usize,
    height: usize,
    bgra: Vec<u8>,
}

/// The host cursor and how many times it changed
type Latest = Mutex<(u64, Option<Arc<Cursor>>)>;

struct CursorWatcher {
    watcher: *mut c_void,
    latest: Box<Latest>,
}

unsafe extern "C" fn change_cursor(context: *mut c_void, cursor: *const RawCursor) {
    let cursor = unsafe { &*cursor };
    let changed = Arc::new(Cursor {
        is_visible: cursor.visible,
        position: [cursor.x, cursor.y, cursor.display_width, cursor.display_height],
        image_id: cursor.image_id,
        system_cursor: cursor.system_cursor,
        hotspot: [cursor.hot_x, cursor.hot_y],
        width: cursor.width.max(0) as usize,
        height: cursor.height.max(0) as usize,
        bgra: if cursor.length == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(cursor.bgra, cursor.length) }.to_vec()
        },
    });
    let mut latest = unsafe { &*context.cast::<Latest>() }.lock();
    latest.0 += 1;
    latest.1 = Some(changed);
}

impl CursorWatcher {
    fn new() -> Self {
        let latest: Box<Latest> = Box::default();
        let context = (&raw const *latest).cast_mut().cast();
        CursorWatcher {
            watcher: unsafe { (platform().watch_cursor)(context, change_cursor) },
            latest,
        }
    }
}

impl Drop for CursorWatcher {
    fn drop(&mut self) {
        if !self.watcher.is_null() {
            unsafe { (platform().unwatch_cursor)(self.watcher) };
        }
    }
}

pub struct Loop<'a> {
    stream: &'a Stream,
    stopping: Arc<AtomicBool>,
    terminated: Option<Instant>,
    cursor: Option<CursorWatcher>,
}

impl<'a> Loop<'a> {
    pub fn new(stream: &'a Stream, stopping: Arc<AtomicBool>) -> Self {
        Loop {
            stream,
            stopping,
            terminated: None,
            cursor: None,
        }
    }

    // Check for both the full shutdown and the shutdown of this broadcast to ensure we can inform
    // connected clients of our graceful termination when we shut down
    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire) || process::is_shutdown_requested()
    }
}

impl Handler for Loop<'_> {
    fn tick(&mut self) -> Option<u32> {
        if self.is_stopping() {
            return None;
        }
        // Polling performs synchronous process cleanup when it observes an exited app. The app's
        // ID then gives the logical lifetime without mistaking lifecycle-gate contention for a
        // terminal app exit.
        process::poll_app();
        let is_game_running = process::get_app_id() > 0;
        let now = Instant::now();
        if is_game_running {
            self.terminated = None;
        } else {
            self.terminated.get_or_insert(now);
        }

        let mut has_controller = false;
        for transport in self.stream.get_sessions() {
            // Don't perform additional session processing if we're shutting down
            if self.is_stopping() {
                break;
            }
            let Some(session) = transport.owner() else {
                continue;
            };
            // The gamepad feedback is drained only by this loop, so a session with a controller
            // attached needs the short wait too: a Steam haptic click or a rumble stop must not
            // sit for up to 150 ms
            has_controller |= session.config.announce.ml_feature_flags & FEATURE_HAPTICS_PCM != 0
                || session.input.has_gamepad();
            let is_game = session.launch.session.role == Role::Game && !session.is_desk;
            let must_stop = is_game && !is_game_running;

            // Remember if we have a session that's waiting for a peer to connect to the control
            // stream. This ensures the clients are properly notified even when the app terminates
            // before they finish connecting.
            if !session.control.lock().connected {
                let has_waited = self.terminated.is_some_and(|terminated| {
                    now.duration_since(terminated) >= Duration::from_secs(1)
                });
                if must_stop && has_waited {
                    info!(
                        "Stopping pending control session because the app terminated before the peer connected."
                    );
                    session.stop(false);
                }
                continue;
            }
            if must_stop {
                info!("Stopping game control session because the app terminated.");
                session.stop(true);
                continue;
            }

            session
                .link
                .drain_feedback(|message| session.send_feedback(&transport, message));
            while let Some(metadata) = session.video.take_hdr_mode() {
                let enabled = metadata.is_some();
                let mut message = Message::new(0x010e);
                message.0.push(enabled.into());
                message.0.extend(metadata.unwrap_or_default().to_bytes());
                if transport.send_control(&message.finish(), false) {
                    debug!("Sent HDR mode: {enabled}");
                } else {
                    warn!("Couldn't send HDR mode");
                }
            }
            // Desk sessions get the host cursor from the desk layout instead
            if session.hides_cursor {
                let watcher = self.cursor.get_or_insert_with(CursorWatcher::new);
                let (serial, cursor) = watcher.latest.lock().clone();
                let mut control = session.control.lock();
                if control.cursor_serial != serial
                    && let Some(cursor) = cursor
                    && control.send_cursor(&transport, &cursor)
                {
                    control.cursor_serial = serial;
                }
            }
        }

        #[cfg(windows)]
        if RUNNING.load(Ordering::Relaxed) > 0 {
            crate::dhhost::apply_pending(None);
            super::try_deferred_start();
        }

        // Haptic samples and gamepad feedback must keep flowing even when the player is not moving.
        // ENet can't be woken from another thread: cursor changes wait for input or this timeout.
        let is_watching = self
            .cursor
            .as_ref()
            .is_some_and(|cursor| !cursor.watcher.is_null());
        Some(if has_controller || is_watching { 5 } else { 150 })
    }

    fn handle(&mut self, transport: &stream::Session, event: Event) {
        let Some(session) = transport.owner() else {
            return;
        };
        // Every PyroWave frame is intra-coded and references nothing: the next frame already
        // recovers
        let recovers = session.config.is_pyrowave();
        let count = |counter: &std::sync::atomic::AtomicU32| {
            let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_add(1)
            });
        };
        match event {
            Event::Connected => {
                session.control.lock().connected = true;
                launches::clear_attached(session.launch.session.id);
            }
            Event::Disconnected => {
                session.mark_client_disconnected();
                session.stop(false);
            }
            Event::Stop => session.stop(false),
            Event::RequestIdr => {
                count(&session.idr_requests);
                if !recovers {
                    session.video.request_idr();
                }
            }
            Event::InvalidateRefFrames(first, last) => {
                count(&session.invalidations);
                if !recovers {
                    session.video.invalidate_references(first, last);
                }
            }
            Event::Loss(lost) => {
                let _ = session.client_losses.try_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |losses| Some(losses.saturating_add(lost)),
                );
            }
            Event::Input(data) => session.input.queue(data),
            Event::Ended => session.control_ended.raise(),
            Event::Shutdown => {
                session.input.reset();
                session.shutdown.raise();
                session.video.shut_down();
                session.control_ended.raise();
            }
        }
    }
}

/// A control message, whose header has its type and the length of what follows
struct Message(Vec<u8>);

impl Message {
    fn new(kind: u16) -> Self {
        let mut bytes = kind.to_le_bytes().to_vec();
        bytes.extend([0; 2]);
        Message(bytes)
    }

    fn push(&mut self, value: u16) {
        self.0.extend(value.to_le_bytes());
    }

    fn finish(mut self) -> Vec<u8> {
        let length = (self.0.len() - 4) as u16;
        self.0[2..4].copy_from_slice(&length.to_le_bytes());
        self.0
    }
}

impl State {
    /// None: the message must not be sent
    fn encode_feedback(&mut self, session: &Session, message: &RawFeedback) -> Option<Vec<u8>> {
        let features = session.config.announce.ml_feature_flags;
        let data = unsafe { message.data() };
        let read = |offset: usize| u16::from_ne_bytes([data[offset], data[offset + 1]]);
        let read_long = |offset: usize| {
            u64::from_ne_bytes(data[offset..offset + 8].try_into().unwrap())
        };
        let read_int = |offset: usize| {
            u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap())
        };
        let id = message.controller;
        let start = |kind: u16| {
            let mut encoded = Message::new(kind);
            encoded.push(id);
            encoded
        };
        let encoded = match message.kind {
            0 => {
                let (low, high) = (read(0), read(2));
                trace!("Rumble: {id} :: {low:04X} :: {high:04X}");
                let mut encoded = Message::new(0x010b);
                encoded.0.extend(0x00C0_FFEEu32.to_le_bytes());
                for value in [id, low, high] {
                    encoded.push(value);
                }
                encoded
            }
            1 => {
                let (left, right) = (read(0), read(2));
                trace!("Rumble triggers: {id} :: {left:04X} :: {right:04X}");
                let mut encoded = start(0x5500);
                encoded.push(left);
                encoded.push(right);
                encoded
            }
            2 => {
                let (rate, kind) = (read(0), data[2]);
                trace!("Motion event state: {id} :: {rate:04X} :: {kind:02X}");
                let mut encoded = start(0x5501);
                encoded.push(rate);
                encoded.0.push(kind);
                encoded
            }
            3 => {
                trace!("RGB: {id} :: {:02X}{:02X}{:02X}", data[0], data[1], data[2]);
                let mut encoded = start(0x5502);
                encoded.0.extend(&data[..3]);
                encoded
            }
            // 0x04: right trigger, 0x08: left trigger; then their types and effects, after the
            // controller number the struct starts with
            4 => {
                let mut encoded = start(0x5503);
                encoded.0.extend(&data[2..25]);
                encoded
            }
            5 => {
                if features & FEATURE_HAPTICS_PCM == 0 {
                    // PCM arrives in frequent chunks; report missing negotiation once per session.
                    if !std::mem::replace(&mut self.warned_about_haptics, true) {
                        warn!(
                            "Dropping waveform haptics because the client session did not negotiate PCM feedback support; mlFeatureFlags={features}"
                        );
                    }
                    return None;
                }
                let sequence = read_int(0);
                let mut encoded = Message::new(0x5601);
                encoded.0.extend([1, 1]);
                encoded.push(id);
                encoded.0.extend(sequence.to_le_bytes());
                encoded.push(240);
                encoded.push(0);
                let samples = encoded.0.len();
                encoded.0.extend(&data[4..964]);
                if let Some(gain) = self.gains.get_mut(usize::from(id)) {
                    gain.apply(
                        &mut encoded.0[samples..],
                        settings::get().input.dualsense_haptics_gain,
                        sequence,
                        Instant::now(),
                    );
                }
                encoded
            }
            // The report's length and the report as the host wrote it, ID first
            6 => {
                let mut encoded = start(0x5504);
                encoded.0.extend(&data[..13]);
                encoded
            }
            // The command (0x87 or 0x8E), the number of (ID, low, high) triples and all of them: the
            // client reads the whole array and trusts the count
            7 => {
                let mut encoded = start(0x5505);
                encoded.0.extend(&data[..29]);
                encoded
            }
            8 => {
                let (owner, generation) = (read_long(0), read_int(8));
                let (sequence, position, flags) = (read_int(12), read_long(16), read(24));
                if session.config.announce.control_protocol_type != 13
                    || features & FEATURE_SPEAKER_PCM == 0
                    || usize::from(id) >= GAMEPADS
                    || generation == 0
                    || owner == 0
                    || position > u64::MAX - 240
                    || flags & !1 != 0
                {
                    return None;
                }
                let mut encoded = Message::new(0x5602);
                encoded.0.extend([2, 1]);
                encoded.push(id);
                encoded.0.extend(generation.to_le_bytes());
                encoded.0.extend(sequence.to_le_bytes());
                encoded.0.extend(position.to_le_bytes());
                encoded.push(240);
                encoded.push(flags);
                encoded.0.extend(owner.to_le_bytes());
                encoded.0.extend(&data[26..986]);
                encoded
            }
            _ => {
                error!("Unknown gamepad feedback message type");
                return None;
            }
        };
        Some(encoded.finish())
    }

    fn send_cursor(&mut self, transport: &stream::Session, cursor: &Cursor) -> bool {
        let is_cached = cursor.is_visible && cursor.image_id != 0;
        let position = self
            .cursor_images
            .iter()
            .position(|image| *image == cursor.image_id);
        let sends_image = is_cached && position.is_none();
        let clamp = |value: i32| value.clamp(0, 0xffff) as u16;

        let mut message = Message::new(0x5602);
        message.0.push(1);
        message
            .0
            .push(u8::from(cursor.is_visible) | u8::from(sends_image) << 1);
        for value in cursor.position {
            message.push(clamp(value));
        }
        let image_id = if is_cached { cursor.image_id } else { 0 };
        message.0.extend(image_id.to_le_bytes());
        message.push(if cursor.is_visible {
            cursor.system_cursor as u16
        } else {
            0
        });
        if sends_image {
            let mut shift = 0;
            while (cursor.width >> shift) * (cursor.height >> shift) > 16000 {
                shift += 1;
            }
            let (width, height) = (cursor.width >> shift, cursor.height >> shift);
            for value in cursor.hotspot {
                message.push(clamp(value));
            }
            message.push(width as u16);
            message.push(height as u16);
            message.0.extend([shift as u8, 0]);
            for y in 0..height {
                for x in 0..width {
                    let pixel = ((y << shift) * cursor.width + (x << shift)) * 4;
                    message.0.extend(&cursor.bgra[pixel..pixel + 4]);
                }
            }
        }
        if !transport.send_control(&message.finish(), false) {
            warn!("Couldn't send host cursor");
            return false;
        }
        if is_cached {
            if let Some(position) = position {
                self.cursor_images.remove(position);
            }
            self.cursor_images.insert(0, cursor.image_id);
            self.cursor_images.truncate(16);
        }
        true
    }
}

impl Session {
    /// Whether the message was sent or dropped on purpose
    fn send_feedback(&self, transport: &stream::Session, message: &RawFeedback) -> bool {
        const HAPTICS: i32 = 5;
        const SPEAKER: i32 = 8;
        let mut control = self.control.lock();
        let Some(encoded) = control.encode_feedback(self, message) else {
            return true;
        };
        let is_audio = matches!(message.kind, HAPTICS | SPEAKER);
        let sent = transport.send_control(&encoded, is_audio);

        let id = usize::from(message.controller);
        let claim_log = |logged: &mut [[bool; 2]; GAMEPADS]| {
            logged
                .get_mut(id)
                .is_some_and(|logged| !std::mem::replace(&mut logged[usize::from(sent)], true))
        };
        let result = if sent { 0 } else { -1 };
        if message.kind == HAPTICS && claim_log(&mut control.logged_haptics) {
            debug!(
                "Waveform haptics ENet queue {} frame; client-relative controller index={id}; mlFeatureFlags={}; result={result}",
                if sent { "accepted" } else { "rejected" },
                self.config.announce.ml_feature_flags
            );
        }
        if message.from_vigem && message.kind == 0 && claim_log(&mut control.logged_vigem) {
            if sent {
                info!(
                    "control_server.send() returned success after ENet accepted the packet into its outgoing queue for sending; ViGEm client-relative controller index={id}"
                );
            } else {
                warn!(
                    "control_server.send() returned failure for ViGEm rumble feedback; ENet queue acceptance was not reported; result={result}; client-relative controller index={id}"
                );
            }
        }
        if !sent {
            warn!("Couldn't send gamepad feedback");
        }
        sent
    }
}
