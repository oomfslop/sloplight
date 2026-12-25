//! The streaming sessions, from an accepted ANNOUNCE until everything they changed is restored

mod broadcast;
mod control;
mod haptics;
pub mod runtime;

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, error, info};
use parking_lot::{Condvar, Mutex};
use serde_json::{Value, json};

use crate::admission::Lifecycle;
#[cfg(target_os = "linux")]
use crate::display_power;
use crate::input::{Input, Link};
use crate::launch::Holds;
use crate::remote_session::Role;
use crate::rtsp::Announce;
use crate::rtsp::launches::Launch;
use crate::stream::{self, SessionConfig, VideoConfig, qos};
use crate::video::{self, Client, Request, Source, StreamConfig, VideoFormat};
use crate::{
    audio, build_info, history, host_stats, monitor, process, remote_session, settings, topology,
    tray,
};
#[cfg(any(windows, target_os = "linux"))]
use crate::frame_limiter;
#[cfg(windows)]
use crate::{desk, keyboard_language, win, win_capture};

#[cfg(windows)]
pub use broadcast::get_video_clock;
use broadcast::BroadcastRef;
#[cfg(windows)]
pub use runtime::{is_busy, terminate_from_host};
use runtime::{Finalize, RUNNING, Reservation, TEARDOWNS};

pub const PYROWAVE: i32 = 3;

/// The RTSP sessions whose settings the frame limiter follows
#[cfg(any(windows, target_os = "linux"))]
static LIMITED: AtomicU32 = AtomicU32::new(0);

/// What a session streams, from its ANNOUNCE and launch
pub struct Config {
    pub announce: Announce,
    pub audio: audio::Config,
    /// The wire budget the client asked for, before parity, audio and overhead are subtracted
    pub requested_bitrate: i32,
    /// 10-bit without HDR
    pub prefers_sdr_10bit: bool,
    pub forces_sdr: bool,
    pub is_rtx_hdr_active: bool,
    pub rtx_hdr_peak_nits: i32,
    pub is_pyrowave_length_prefixed: bool,
}

impl Config {
    pub fn is_pyrowave(&self) -> bool {
        self.announce.video_format == PYROWAVE
    }

    pub fn is_hdr(&self) -> bool {
        self.announce.dynamic_range != 0 && !self.prefers_sdr_10bit && !self.forces_sdr
    }

    fn get_codec_name(&self) -> &'static str {
        match self.announce.video_format {
            0 => "H.264",
            1 => "HEVC",
            2 => "AV1",
            PYROWAVE => "PyroWave",
            _ => "Unknown",
        }
    }
}

#[derive(Default)]
struct Signal(Mutex<bool>, Condvar);

impl Signal {
    fn raise(&self) {
        *self.0.lock() = true;
        self.1.notify_all();
    }

    fn wait(&self) {
        self.1.wait_while(&mut self.0.lock(), |raised| !*raised);
    }

    fn wait_for(&self, timeout: Duration) -> bool {
        let mut raised = self.0.lock();
        self.1.wait_while_for(&mut raised, |raised| !*raised, timeout);
        *raised
    }
}

/// Leaves the host cursor out of the shared capture
struct CursorHide;

impl CursorHide {
    fn new() -> Self {
        video::add_cursor_hide_request(1);
        CursorHide
    }
}

impl Drop for CursorHide {
    fn drop(&mut self) {
        video::add_cursor_hide_request(-1);
    }
}

struct DeskStream(#[cfg_attr(not(windows), allow(dead_code))] String);

impl DeskStream {
    fn new(client: &str) -> Self {
        #[cfg(windows)]
        desk::start_session(client);
        info!("Desk stream started for client {client}");
        DeskStream(client.into())
    }
}

impl Drop for DeskStream {
    fn drop(&mut self) {
        #[cfg(windows)]
        desk::end_session(std::mem::take(&mut self.0));
    }
}

/// What ends with the session, in the order of the teardown
struct Resources {
    cursor: Option<CursorHide>,
    desk: Option<DeskStream>,
    video: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
    audio_hold: Option<Arc<audio::Hold>>,
    /// The app's display outlives the capture's imports of it
    #[cfg(any(windows, target_os = "linux"))]
    display: Option<topology::CaptureReference>,
    #[cfg(target_os = "linux")]
    power: Option<Arc<display_power::Hold>>,
    /// Last: the stream's sockets close with its last user
    broadcast: Option<BroadcastRef>,
}

const RUNNING_STATE: u8 = 0;
const STOPPING_STATE: u8 = 1;

pub struct Session {
    pub launch: Arc<Launch>,
    pub config: Config,
    /// Its history entry, unlike the client's UUID one for each stream
    history_uuid: String,
    pub is_input_only: bool,
    pub is_audio_disabled: bool,
    /// Lives independently of the configured application
    pub is_desk: bool,
    hides_cursor: bool,
    size: Mutex<(i32, i32)>,
    bitrate: AtomicI32,
    requested_bitrate: AtomicI32,
    started: Instant,
    gpu_model: Mutex<String>,
    video: Arc<Client>,
    link: Arc<Link>,
    input: Arc<Input>,
    transport: Mutex<Option<Arc<stream::Session>>>,
    resources: Mutex<Resources>,
    state: AtomicU8,
    is_client_disconnected: AtomicBool,
    shutdown: Signal,
    /// The control thread let go of the session
    control_ended: Signal,
    control: Mutex<control::State>,
    idr_requests: AtomicU32,
    invalidations: AtomicU32,
    client_losses: AtomicI64,
}

/// Stops the session when its thread ends, however it does
struct StopGuard(Arc<Session>);

impl Drop for StopGuard {
    fn drop(&mut self) {
        self.0.stop(false);
    }
}

/// None: the stream couldn't start, before anything knew the session
pub type StartError = Option<String>;

#[cfg(any(windows, target_os = "linux"))]
fn retain_display(launch: &Launch) -> Result<Option<topology::CaptureReference>, StartError> {
    let session = &launch.session;
    if session.role != Role::Game {
        return Ok(None);
    }
    let app = process::get_active_game();
    let (token, owner) = match session.normal_vdd_identity_token {
        0 => (app.vdd_token, app.client_uuid.as_str()),
        token if session.normal_vdd_owner_uuid.is_empty() => (token, session.get_device_uuid()),
        token => (token, session.normal_vdd_owner_uuid.as_str()),
    };
    if token != 0 {
        return topology::retain_normal_game_capture(owner, token)
            .map(Some)
            .ok_or_else(|| {
                Some("The app's display ownership ended before capture could start".into())
            });
    }
    if topology::is_normal_capture_draining() {
        return Err(Some(
            "The previous app's display is still being released".into(),
        ));
    }
    Ok(None)
}

impl Session {
    /// The caller holds the lifecycle gate and the settings' read gate
    pub fn start(
        launch: Arc<Launch>,
        config: Config,
        holds: Holds,
        peer_address: &str,
    ) -> Result<Arc<Session>, StartError> {
        let options = &launch.session;
        let settings = settings::get();
        let is_desk = !options.desk_display.is_empty();
        let desk = is_desk.then(|| DeskStream::new(&options.client_uuid));
        // A desk has a producer of its own and hides the cursor there; only
        // shared-display sessions need the process-wide request.
        let hides_cursor = options.hide_cursor && !is_desk;
        let cursor = hides_cursor.then(CursorHide::new);
        #[cfg(any(windows, target_os = "linux"))]
        let display = retain_display(&launch)?;

        let is_input_only = options.role == Role::Input;
        let is_audio_disabled = if is_desk {
            !options.desk_audio
        } else {
            is_input_only
                || (options.role == Role::Monitor && settings.video.remote_monitor_mute_audio)
        };
        let source = if is_desk {
            Source::ExactOutput(Some(options.desk_display.clone()))
        } else {
            match options.role {
                Role::Input => Source::Black,
                Role::Monitor => match &options.remote_capture_output {
                    Some(output) if !output.is_empty() => {
                        Source::ExactOutput(Some(output.clone()))
                    }
                    _ => {
                        return Err(Some(
                            "Remote Monitor launch is missing its exact capture output".into(),
                        ));
                    }
                },
                _ => Source::ActiveOutput,
            }
        };
        let (source_id, output) = match &source {
            Source::ActiveOutput => (0, ""),
            Source::ExactOutput(output) => (1, output.as_deref().unwrap_or_default()),
            Source::Black => (2, ""),
        };
        info!(
            "Session capture source: role={} source={source_id} output='{output}'.",
            options.role as u8
        );
        #[cfg(windows)]
        if options.virtual_display {
            crate::dhhost::set_feeding(true);
        }
        let announce = &config.announce;
        if announce.encryption_flags & stream::SS_ENC_VIDEO != 0 {
            info!("Video encryption enabled");
        }

        let broadcast = BroadcastRef::acquire().map_err(|()| None)?;
        let link = Arc::new(Link::default());
        let input = Input::new(
            link.clone(),
            options.guide_button.0,
            options.guide_button.1,
            options.gcpersist,
        );
        let is_pyrowave = config.is_pyrowave();
        // Each protocol's own choice; bitrate changes update both
        let (first, second) = if is_pyrowave {
            (config.requested_bitrate, announce.bitrate)
        } else {
            (announce.bitrate, config.requested_bitrate)
        };
        let paced_bitrate = if first > 0 { first } else { second };
        let mut key = [0; 16];
        for (to, from) in key.iter_mut().zip(&options.gcm_key) {
            *to = *from;
        }

        let gpu_model = get_adapter_name();
        let stream = broadcast.stream();
        let session = Arc::new_cyclic(|owner: &Weak<Session>| {
            let announce = &config.announce;
            let transport = stream.add_session(
                SessionConfig {
                    key,
                    iv: options.iv,
                    ping_payload: &options.av_ping_payload,
                    peer_address,
                    connect_data: options.control_connect_data,
                    control_protocol_type: announce.control_protocol_type,
                    encryption_flags: announce.encryption_flags,
                    ml_feature_flags: announce.ml_feature_flags,
                    audio_packet_duration: config.audio.packet_duration as u32,
                    ping_timeout: Duration::from_millis(settings.stream.ping_timeout as u64),
                    peer_timeout_ms: settings::get_control_peer_timeout(),
                    bitrate_kbps: paced_bitrate,
                    video: VideoConfig {
                        packet_size: announce.packet_size,
                        min_required_fec_packets: announce.min_required_fec_packets,
                        framerate: announce.framerate,
                        pyrowave: is_pyrowave,
                        fec_percentage: settings.stream.fec_percentage,
                        pyrowave_critical_fec_percentage: settings
                            .stream
                            .pyrowave_critical_fec_percentage,
                        max_batch_size_kb: settings.stream.video_max_batch_size_kb,
                        pacing_batch_demand_limit: settings.stream.pacing_batch_demand_limit,
                        // PyroWave keeps its own pacing; the controller only serves ordinary video.
                        adaptive_pacing: settings.stream.host_adaptive_pacing && !is_pyrowave,
                        pyrowave_peer_link_bps: announce.pyrowave_peer_link_bps,
                        pyrowave_peer_pace_bps: announce.pyrowave_peer_pace_bps,
                    },
                },
                owner.clone(),
            );
            let video = Client::new(transport.id, stream.frames.clone(), link.clone());
            Session {
                history_uuid: uuid::Uuid::new_v4().to_string().to_uppercase(),
                is_input_only,
                is_audio_disabled,
                is_desk,
                hides_cursor,
                size: Mutex::new((announce.width, announce.height)),
                bitrate: announce.bitrate.into(),
                requested_bitrate: config.requested_bitrate.into(),
                started: Instant::now(),
                gpu_model: Mutex::new(gpu_model),
                video,
                link,
                input,
                transport: Mutex::new(Some(transport)),
                resources: Mutex::new(Resources {
                    cursor,
                    desk,
                    video: None,
                    audio: None,
                    audio_hold: holds.audio,
                    #[cfg(any(windows, target_os = "linux"))]
                    display,
                    #[cfg(target_os = "linux")]
                    power: holds.power,
                    broadcast: Some(broadcast),
                }),
                state: AtomicU8::new(RUNNING_STATE),
                is_client_disconnected: AtomicBool::new(false),
                shutdown: Signal::default(),
                control_ended: Signal::default(),
                control: Mutex::default(),
                idr_requests: AtomicU32::new(0),
                invalidations: AtomicU32::new(0),
                client_losses: AtomicI64::new(0),
                launch: launch.clone(),
                config,
            }
        });
        session.spawn_threads(source);
        session.record_start();
        session.enter_runtime();
        Ok(session)
    }

    fn spawn_threads(self: &Arc<Self>, source: Source) {
        let mut resources = self.resources.lock();
        if !self.is_audio_disabled {
            let session = StopGuard(self.clone());
            resources.audio = Some(spawn("session::audio", move || session.0.run_audio()));
        }
        let session = StopGuard(self.clone());
        resources.video = Some(spawn("session::video", move || {
            session.0.run_video(source);
        }));
    }

    fn transport(&self) -> Option<Arc<stream::Session>> {
        self.transport.lock().clone()
    }

    fn run_video(&self, source: Source) {
        let Some(transport) = self.transport() else {
            return;
        };
        let Some(peer) = transport.wait_ping(true) else {
            return;
        };
        // Enable local prioritization and QoS tagging on video traffic if requested by the client
        let _qos = qos::enable(
            transport.stream().socket(true),
            peer,
            true,
            self.config.announce.video_qos_type != 0,
        );
        debug!("Start capturing Video");
        let Some(request) = self.create_video_request(source) else {
            error!("Unknown video format");
            return;
        };
        video::run(self.video.clone(), request);
    }

    fn create_video_request(&self, source: Source) -> Option<Request> {
        let config = &self.config;
        let announce = &config.announce;
        let options = &self.launch.session;
        Some(Request {
            stream: StreamConfig {
                width: announce.width,
                height: announce.height,
                framerate: announce.framerate,
                framerate_x100: announce.framerate_x100,
                bitrate_kbps: announce.bitrate,
                slices_per_frame: announce.slices_per_frame,
                reference_frames: announce.num_ref_frames,
                format: match announce.video_format {
                    0 => VideoFormat::H264,
                    1 => VideoFormat::Hevc,
                    2 => VideoFormat::Av1,
                    PYROWAVE => VideoFormat::Pyrowave,
                    _ => return None,
                },
                is_ten_bit: announce.dynamic_range != 0,
                is_yuv444: announce.chroma_sampling_type == 1,
                forces_sdr: config.forces_sdr,
                prefers_ten_bit_sdr: config.prefers_sdr_10bit,
                has_rtx_hdr: config.is_rtx_hdr_active,
                has_intra_refresh: announce.enable_intra_refresh != 0,
                is_vrr_low_latency: options.client_vrr_requested,
                is_efficient: options.efficient_encoding,
                needs_stable_images: false,
                desk_client: if self.is_desk {
                    options.client_uuid.clone()
                } else {
                    String::new()
                },
            },
            source,
            csc_mode: announce.encoder_csc_mode,
            encoding_framerate: announce.encoding_framerate,
            client_bitrate_kbps: config.requested_bitrate,
            rtx_hdr_peak_nits: config.rtx_hdr_peak_nits,
            hides_cursor: self.is_desk,
            is_quiet_idle: options.quiet_idle,
            packet_size: if config.is_pyrowave() {
                announce.packet_size
            } else {
                0
            },
            is_length_prefixed: config.is_pyrowave_length_prefixed,
            min_parity_shards: announce.min_required_fec_packets.max(2) as usize,
        })
    }

    fn run_audio(&self) {
        let Some(transport) = self.transport() else {
            return;
        };
        let Some(peer) = transport.wait_ping(false) else {
            return;
        };
        // Enable local prioritization and QoS tagging on audio traffic if requested by the client
        let _qos = qos::enable(
            transport.stream().socket(false),
            peer,
            false,
            self.config.announce.audio_qos_type != 0,
        );
        debug!("Start capturing Audio");
        audio::capture(&transport, &self.config.audio, |timeout_ms| {
            match u64::try_from(timeout_ms) {
                Ok(timeout) => self.shutdown.wait_for(Duration::from_millis(timeout)),
                Err(_) => {
                    self.shutdown.wait();
                    true
                }
            }
        });
    }

    fn record_start(&self) {
        let server_version = if build_info::PRERELEASE.is_empty() {
            build_info::VERSION.into()
        } else {
            format!("{} {}", build_info::VERSION, build_info::PRERELEASE)
        };
        let announce = &self.config.announce;
        history::begin_session(history::Session {
            uuid: self.history_uuid.clone(),
            device_name: self.launch.session.device_name.clone(),
            app_name: process::get_last_app_name(),
            width: announce.width,
            height: announce.height,
            target_fps: announce.framerate,
            encoder_bitrate_kbps: announce.bitrate,
            requested_bitrate_kbps: self.get_requested_bitrate(),
            codec: self.config.get_codec_name().into(),
            hdr: self.config.is_hdr(),
            yuv444: announce.chroma_sampling_type != 0,
            audio_channels: self.get_audio_channels(),
            server_version,
            stream_gpu_model: self.gpu_model.lock().clone(),
        });
    }

    fn get_requested_bitrate(&self) -> i32 {
        match self.requested_bitrate.load(Ordering::Relaxed) {
            0 => self.bitrate.load(Ordering::Relaxed),
            requested => requested,
        }
    }

    fn get_audio_channels(&self) -> i32 {
        if self.is_audio_disabled {
            0
        } else {
            self.config.audio.channels
        }
    }

    /// Counts the session and starts what the first one starts
    fn enter_runtime(&self) {
        let is_first = RUNNING.fetch_add(1, Ordering::AcqRel) == 0;
        #[cfg(any(windows, target_os = "linux"))]
        let is_first_limited = !self.launch.session.secondary_game_client
            && LIMITED.fetch_add(1, Ordering::AcqRel) == 0;
        #[cfg(not(any(windows, target_os = "linux")))]
        let is_first_limited = false;
        host_stats::add_stream();
        // The stream's limiter doesn't depend on the application's launch
        #[cfg(any(windows, target_os = "linux"))]
        if is_first_limited {
            let options = &self.launch.session;
            frame_limiter::set_stream(&frame_limiter::Stream {
                fps: self.config.announce.framerate,
                display_refresh_millihz: options.client_display_refresh_millihz,
                lossless_rtss_limit: options.lossless_scaling_rtss_limit.unwrap_or(0),
                lossless_target_fps: options.lossless_scaling_target_fps.unwrap_or(0),
                frame_generation_provider: options.frame_generation_provider.clone(),
                frame_generation_enabled: options.frame_generation_enabled,
                lossless_scaling_framegen: options.lossless_scaling_framegen,
                uses_virtual_display: options.virtual_display,
                #[cfg(target_os = "linux")]
                is_10_bit: self.config.announce.dynamic_range != 0,
                #[cfg(target_os = "linux")]
                prefers_sdr_10bit: self.config.prefers_sdr_10bit,
                #[cfg(target_os = "linux")]
                forces_sdr: self.config.forces_sdr,
            });
        }
        if is_first || is_first_limited {
            start_shared(is_first_limited);
        }
        if is_first {
            tray::show_playing(&process::get_last_app_name());
            // Notify only when neither virtual gamepad backend is installed and usable
            #[cfg(windows)]
            if !crate::host_api::is_vigem_installed() && !crate::input::has_gamepad_driver() {
                tray::show_vigem_missing();
            }
        }
    }

    pub fn get_state(&self) -> &'static str {
        if self.is_running() { "running" } else { "stopping" }
    }

    pub fn is_running(&self) -> bool {
        self.state.load(Ordering::Acquire) == RUNNING_STATE
    }

    pub fn has_running_video(&self) -> bool {
        self.is_running() && !self.is_input_only
    }

    pub fn mark_client_disconnected(&self) {
        self.is_client_disconnected.store(true, Ordering::Release);
    }

    /// The first stop decides whether the client is told
    pub fn stop(&self, graceful: bool) {
        let transport = self.transport.lock();
        if !self.is_running() {
            return;
        }
        // What the shutdown changes comes before the state that lets the control thread detach
        // the session
        self.input.reset();
        self.shutdown.raise();
        self.video.shut_down();
        self.state.store(STOPPING_STATE, Ordering::Release);
        if let Some(transport) = &*transport {
            transport.request_stop(graceful);
        }
    }

    /// Whether the session streams at the bitrate now
    pub fn set_bitrate(&self, kbps: i32) {
        self.bitrate.store(kbps, Ordering::Relaxed);
        self.requested_bitrate.store(kbps, Ordering::Relaxed);
        if let Some(transport) = &*self.transport.lock() {
            transport.video_stats.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        self.video.set_bitrate(kbps);
    }

    /// False if the session has to reconnect for another size
    #[cfg(windows)]
    pub fn resize_desk(&self, client: &str, width: i32, height: i32) -> bool {
        // PyroWave's encode loop doesn't rebuild for a new size
        if !self.is_desk
            || self.launch.session.client_uuid != client
            || !self.is_running()
            || self.config.is_pyrowave()
        {
            return false;
        }
        *self.size.lock() = (width, height);
        self.video.resize(width, height);
        true
    }

    pub fn describe(&self) -> Value {
        let mut gpu_model = self.gpu_model.lock();
        if gpu_model.is_empty() {
            *gpu_model = get_adapter_name();
        }
        let announce = &self.config.announce;
        let (width, height) = *self.size.lock();
        let transport = self.transport.lock();
        let get = |read: fn(&stream::VideoStats) -> i64| {
            transport.as_ref().map_or(0, |t| read(&t.video_stats))
        };
        json!({
            "uuid": self.history_uuid,
            "device_name": self.launch.session.device_name,
            "width": width,
            "height": height,
            "fps": announce.framerate,
            "encoder_bitrate_kbps": self.bitrate.load(Ordering::Relaxed),
            "requested_bitrate_kbps": self.get_requested_bitrate(),
            "video_format": announce.video_format,
            "codec": self.config.get_codec_name(),
            "hdr": self.config.is_hdr(),
            "yuv444": announce.chroma_sampling_type != 0,
            "audio_channels": self.get_audio_channels(),
            "stream_gpu_model": *gpu_model,
            "state": self.get_state(),
            "frames_sent": get(|s| s.frames_sent.load(Ordering::Relaxed) as i64),
            "packets_sent": get(|s| s.packets_sent.load(Ordering::Relaxed) as i64),
            "bytes_sent": get(|s| s.bytes_sent.load(Ordering::Relaxed) as i64),
            "idr_requests": self.idr_requests.load(Ordering::Relaxed),
            "invalidate_ref_count": self.invalidations.load(Ordering::Relaxed),
            "client_reported_losses": self.client_losses.load(Ordering::Relaxed),
            "encode_latency_ms": get(|s| s.encode_latency_us10.load(Ordering::Relaxed).into()) as f64 / 10.0,
            "last_frame_index": get(|s| s.last_frame_index.load(Ordering::Relaxed)),
            "uptime_seconds": self.started.elapsed().as_secs_f64(),
        })
    }

    /// Waits for the stopped session and restores what it changed. `holds_lifecycle`: the caller
    /// already has the gate, else it's taken once the threads ended.
    pub fn join(&self, holds_lifecycle: bool) {
        let teardown = Reservation::new(&TEARDOWNS);
        let mut resources = {
            let mut resources = self.resources.lock();
            Resources {
                cursor: resources.cursor.take(),
                desk: resources.desk.take(),
                video: resources.video.take(),
                audio: resources.audio.take(),
                audio_hold: resources.audio_hold.take(),
                #[cfg(any(windows, target_os = "linux"))]
                display: resources.display.take(),
                #[cfg(target_os = "linux")]
                power: resources.power.take(),
                broadcast: resources.broadcast.take(),
            }
        };
        // Release input before any potentially hung capture joins
        self.input.reset();
        #[cfg(windows)]
        keyboard_language::clear();
        drop(resources.cursor.take());
        drop(resources.desk.take());
        self.join_threads(&mut resources);
        drop(resources.audio_hold.take());

        // The watchdog ends with the joins, which are the unbounded and unrecoverable part.
        // Everything below waits on the lifecycle gate, which other threads legitimately hold for
        // much longer: ending an app blocks for each undo command, and launches probe encoders
        // under it. Trapping on that would kill every other live stream.
        let own_gate = (!holds_lifecycle).then(Lifecycle::lock);
        // The app may already have exited, but its output must survive until this capture has
        // joined and released every encoder and conversion import
        #[cfg(any(windows, target_os = "linux"))]
        drop(resources.display.take());
        topology::release_drained_normal_game_identities();
        monitor::reconcile_owners();
        self.release_role();
        let is_finalized = self.leave_runtime();
        #[cfg(target_os = "linux")]
        drop(resources.power.take());
        info!("Session ended");
        // The capture's adapter wasn't known yet when the session started
        let gpu_model = if history::is_available() {
            get_adapter_name()
        } else {
            String::new()
        };
        history::end_session(&self.history_uuid, &gpu_model);
        if is_finalized {
            // The activity check of the deferred settings mustn't see this teardown, while the
            // cleanup's tail stays visible
            let _cleanup = runtime::reserve_cleanup();
            drop(teardown);
            // After the session's end was queued: the reload may disable the history
            settings::apply_deferred();
        } else {
            drop(teardown);
        }
        drop(own_gate);
        drop(self.transport.lock().take());
        drop(resources);
        // glibc keeps what the encoder's threads freed in their arenas
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if !runtime::has_capture_owner(false) {
            unsafe { libc::malloc_trim(0) };
        }
    }

    fn join_threads(&self, resources: &mut Resources) {
        // Current Nvidia drivers have a bug where NVENC can deadlock the encoder thread with
        // hardware-accelerated GPU scheduling enabled. If this happens, we will terminate ourselves
        // and the service can restart. The alternative is that Sunshine can never start another
        // session until it's manually restarted.
        let stage = Arc::new(Mutex::new(""));
        let (done, joined) = mpsc::channel::<()>();
        let watchdog = {
            let stage = stage.clone();
            thread::Builder::new().spawn(move || {
                if joined.recv_timeout(Duration::from_secs(10)) == Err(RecvTimeoutError::Timeout) {
                    error!(
                        "Hang detected! Session failed to terminate in 10 seconds. Stuck waiting for: {}",
                        stage.lock()
                    );
                    trap();
                }
            })
        };
        let wait_for = |name| {
            *stage.lock() = name;
            debug!("Waiting for {name} to end...");
        };
        let join = |thread: Option<JoinHandle<()>>| {
            if thread.is_some_and(|thread| thread.join().is_err()) {
                error!("The session's {} panicked", stage.lock());
            }
        };
        wait_for("video thread");
        join(resources.video.take());
        wait_for("audio thread");
        join(resources.audio.take());
        wait_for("control end");
        self.control_ended.wait();
        drop(done);
        match watchdog {
            Ok(watchdog) => drop(watchdog.join()),
            Err(e) => error!("Unable to create the session join deadline watchdog: {e}"),
        }
    }

    fn release_role(&self) {
        let session = &self.launch.session;
        let (client, generation) = (session.get_device_uuid(), session.role_generation);
        if client.is_empty() {
            return;
        }
        match session.role {
            Role::Monitor => {
                let video = settings::get().video;
                let disconnected = self.is_client_disconnected.load(Ordering::Acquire);
                if video.remote_monitor_disconnect_on_stream_end
                    || (video.remote_monitor_disconnect_on_client_disconnect && disconnected)
                {
                    let reason = if disconnected {
                        "Remote Monitor client disconnected"
                    } else {
                        "Remote Monitor stream ended"
                    };
                    if monitor::release(client, generation, reason) {
                        remote_session::forget_owner(client, Role::Monitor, generation);
                    }
                } else {
                    // Retain the exact display and desired mode so this paired client can resume
                    // the Remote Monitor without changing any peer's topology
                    topology::notify_transport_lost(client, generation);
                }
            }
            Role::Input => crate::launch::notify_input_lost(client, generation),
            _ => {}
        }
    }

    /// Restores what the last session restores, returning whether the shared state was finalized
    fn leave_runtime(&self) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        #[cfg_attr(not(windows), allow(unused_variables))]
        let was_last_limited = !self.launch.session.secondary_game_client
            && LIMITED.fetch_sub(1, Ordering::AcqRel) == 1;
        let was_last = RUNNING.fetch_sub(1, Ordering::AcqRel) == 1;
        host_stats::remove_stream();
        if !was_last {
            // A deferred start must not apply a departed settings owner's policy while only
            // secondary transports remain
            #[cfg(windows)]
            if was_last_limited && let Some(limits_frames) = DEFERRED.lock().as_mut() {
                *limits_frames = false;
            }
            return false;
        }
        if process::get_app_id() > 0 {
            tray::show_pausing(&process::get_last_app_name());
        }
        #[cfg(windows)]
        {
            cancel_deferred_start();
            let keeps_rtss = process::get_app_id() > 0 || runtime::has_shared_owner(true);
            frame_limiter::stop_stream(keeps_rtss);
        }
        #[cfg(target_os = "linux")]
        frame_limiter::stop_stream(false);
        runtime::finalize(
            "rtsp_session_end",
            Finalize {
                ignores_current_teardown: true,
                keeps_deferred_settings: true,
                virtual_display: self.launch.session.virtual_display_guid_bytes,
                ..Default::default()
            },
        )
    }
}

/// The adapter that renders the captured display, empty if unknown
fn get_adapter_name() -> String {
    #[cfg(windows)]
    return win_capture::get_capture_adapter_name();
    #[cfg(not(windows))]
    String::new()
}

fn spawn<T: Send + 'static>(
    name: &str,
    run: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    thread::Builder::new()
        .name(name.into())
        .spawn(run)
        .expect("couldn't start a thread")
}

/// A thread all the sessions need: the service restarts the server if it panics
pub fn spawn_shared<T: Send + 'static>(
    name: &'static str,
    run: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    spawn(name, move || run_shared(name, run))
}

pub fn run_shared<T>(name: &str, run: impl FnOnce() -> T) -> T {
    panic::catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| abort_after_panic(name))
}

pub fn abort_after_panic(name: &str) -> ! {
    error!("{name} panicked, ending the server");
    log::logger().flush();
    std::process::abort()
}

/// Stops in the debugger, or ends the process
pub fn trap() {
    #[cfg(windows)]
    unsafe {
        windows::Win32::System::Diagnostics::Debug::DebugBreak();
    }
    #[cfg(unix)]
    unsafe {
        libc::raise(libc::SIGTRAP);
    }
}

/// The start of the shared state waiting for the user to sign in, with whether it limits frames
#[cfg(windows)]
static DEFERRED: Mutex<Option<bool>> = Mutex::new(None);

#[cfg(windows)]
fn cancel_deferred_start() {
    *DEFERRED.lock() = None;
}

#[cfg_attr(target_os = "macos", allow(unused_variables))]
fn start_shared(limits_frames: bool) {
    #[cfg(windows)]
    {
        let is_deferred = win::is_running_as_system() && win::get_user_token(false).is_none();
        *DEFERRED.lock() = is_deferred.then_some(limits_frames);
        if is_deferred {
            if limits_frames {
                info!("Stream-start actions deferred until user session is ready.");
            }
            return;
        }
    }
    #[cfg(any(windows, target_os = "linux"))]
    if limits_frames {
        frame_limiter::start_stream();
    }
    runtime::start_platform();
}

/// Polled by the control thread, so it never waits for the lifecycle gate
#[cfg(windows)]
fn try_deferred_start() {
    if DEFERRED.lock().is_none() || win::get_user_token(false).is_none() {
        return;
    }
    let Some(_lifecycle) = Lifecycle::try_lock() else {
        return;
    };
    let Some(limits_frames) = DEFERRED.lock().take() else {
        return;
    };
    if RUNNING.load(Ordering::Acquire) == 0 {
        debug!("Stream-start actions skipped because no active RTSP stream remains.");
        return;
    }
    info!("Stream-start actions applied after user session became available.");
    if limits_frames {
        frame_limiter::start_stream();
    }
    runtime::start_platform();
}
