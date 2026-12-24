//! The launches waiting for their client's RTSP connection, and the sessions they became

use std::net::IpAddr;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use parking_lot::Mutex;
use serde_json::Value;

use super::{Announce, ENCRYPTION_MODE_MANDATORY, Reply, SS_ENC_AUDIO, SS_ENC_VIDEO};
use crate::admission::{self, Lifecycle};
use crate::launch::{self, Holds, LaunchSession};
use crate::remote_session::Role;
use crate::session::runtime::{self, Finalize, reserve_cleanup};
use crate::session::{self, Config, Session, StartError, spawn_shared};
use crate::stream::route;
use crate::{audio, clients, network, process, settings, topology, video};

pub struct Launch {
    pub session: LaunchSession,
    /// Taken by the session, or released once the launch ends without one
    holds: Mutex<Holds>,
    expires: Instant,
    /// What DESCRIBE offered: ANNOUNCE must explicitly accept this exact codec before the encoder
    /// is selected
    offered_audio_codec: Mutex<&'static str>,
    has_session: AtomicBool,
}

struct Pending {
    launches: Vec<Arc<Launch>>,
    /// Why plaintext RTSP can't route a launch
    plaintext_warning: String,
}

/// Never held while another lock is taken or anything is joined
static PENDING: Mutex<Pending> = Mutex::new(Pending {
    launches: Vec::new(),
    plaintext_warning: String::new(),
});

struct Sessions {
    list: Vec<Arc<Session>>,
    /// A launch that will stream HDR is pending
    is_hdr_pending: bool,
}

/// Never held while anything is joined
static SESSIONS: Mutex<Sessions> = Mutex::new(Sessions {
    list: Vec::new(),
    is_hdr_pending: false,
});

/// The virtual display of the last launch that ended without a session, until the last startup
/// finished. Used with the lifecycle gate held.
static ABANDONED_DISPLAY: Mutex<[u8; 16]> = Mutex::new([0; 16]);

enum Job {
    Start(Box<Startup>),
    /// Tells the topology that the monitor launch ended without a session
    Abandon(Arc<Launch>),
    /// Ends the launches whose client connected its control stream
    Attach(Vec<Arc<Launch>>),
}

struct Startup {
    launch: Arc<Launch>,
    config: Config,
    audio_codec: &'static str,
    peer_address: String,
    reply: Reply,
    reservation: Reservation,
}

static WORKER: Mutex<Option<Sender<Job>>> = Mutex::new(None);
static STOPPING: AtomicBool = AtomicBool::new(false);
/// The admission tickets of the queued and running startups
static STARTING: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// A startup that counts as a stream until dropped
struct Reservation(u64);

impl Reservation {
    fn new(ticket: u64) -> Self {
        STARTING.lock().push(ticket);
        Reservation(ticket)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut starting = STARTING.lock();
        if let Some(index) = starting.iter().position(|ticket| *ticket == self.0) {
            starting.swap_remove(index);
        }
    }
}

/// Only startups of the current open epoch own the capture: the host's shortcut has drained the
/// running ones before it invalidates the queued ones
fn is_starting() -> bool {
    let current = admission::get_ticket();
    current & 1 == 0 && STARTING.lock().contains(&current)
}

impl Launch {
    pub fn offer_audio_codec(&self) -> &'static str {
        let format = settings::get().audio.format.to_str();
        let offer = match format.as_str() {
            "ac3" if audio::has_dolby(false) => "AC3",
            "eac3" if audio::has_dolby(true) => "EAC3",
            _ => "",
        };
        *self.offered_audio_codec.lock() = offer;
        offer
    }

    /// Socket candidates and queued startups can retain the launch after it ended
    fn release_holds(&self) {
        let holds = std::mem::take(&mut *self.holds.lock());
        drop(holds);
    }

    /// The caller holds the lifecycle gate, so a startup either failed its admission or has
    /// published its session
    fn abandon_monitor(&self) {
        let session = &self.session;
        if session.role == Role::Monitor
            && !session.client_uuid.is_empty()
            && !self.has_session.load(Ordering::Acquire)
        {
            topology::notify_transport_lost(&session.client_uuid, session.role_generation);
        }
    }

    /// Without the lifecycle gate, which the caller may or may not hold
    fn queue_monitor_abandonment(self: &Arc<Self>) {
        if self.session.role != Role::Monitor
            || self.session.client_uuid.is_empty()
            || STOPPING.load(Ordering::Acquire)
        {
            return;
        }
        let queued = WORKER
            .lock()
            .as_ref()
            .is_some_and(|worker| worker.send(Job::Abandon(self.clone())).is_ok());
        if !queued {
            warn!("Could not queue abandoned Remote Monitor reconciliation");
        }
    }
}

/// Publishes the launch to RTSP, discarded unless its client connects within the ping timeout
pub fn raise(session: LaunchSession, holds: Holds) -> bool {
    let Some(_activity) = admission::enter() else {
        return false;
    };
    let id = session.id;
    if id == 0 {
        return false;
    }
    expire();
    let timeout = settings::get().stream.ping_timeout.max(0) as u64;
    {
        let mut pending = PENDING.lock();
        let launches = &pending.launches;
        if launches.len() >= topology::MAX_CLIENTS * 2 {
            error!("RTSP pending-launch registry is full; refusing launch {id}");
            return false;
        }
        if launches.iter().any(|launch| launch.session.id == id) {
            error!("RTSP pending-launch ID collision for {id}");
            return false;
        }
        if !session.rtsp_encrypted
            && launches.iter().any(|launch| {
                !launch.session.rtsp_encrypted
                    && launch.session.rtsp_source_address == session.rtsp_source_address
            })
        {
            pending.plaintext_warning = "Plaintext RTSP has more than one pending launch for one source address; rejecting the new launch.".into();
            error!("{}", pending.plaintext_warning);
            return false;
        }
        pending.launches.push(Arc::new(Launch {
            session,
            holds: Mutex::new(holds),
            expires: Instant::now() + Duration::from_millis(timeout),
            offered_audio_codec: Mutex::new(""),
            has_session: AtomicBool::new(false),
        }));
    }
    update_pending_hdr();
    true
}

pub fn get_plaintext_warning() -> String {
    PENDING.lock().plaintext_warning.clone()
}

fn take_pending(matches: impl Fn(&Launch) -> bool) -> Vec<Arc<Launch>> {
    PENDING
        .lock()
        .launches
        .extract_if(.., |launch| matches(launch))
        .collect()
}

fn expire() {
    let Some(_activity) = admission::enter() else {
        return;
    };
    let now = Instant::now();
    let expired = take_pending(|launch| launch.expires <= now);
    for launch in &expired {
        launch.release_holds();
        launch.queue_monitor_abandonment();
        warn!(
            "RTSP pending launch expired: {} client={}",
            launch.session.id, launch.session.client_uuid
        );
    }
    for launch in &expired {
        let session = &launch.session;
        if session.role == Role::Input {
            launch::notify_input_lost(&session.client_uuid, session.role_generation);
        }
    }
    if !expired.is_empty() {
        update_pending_hdr();
    }
}

/// The plaintext launch of the address, then the encrypted ones, whose keys tell them apart
pub fn find_candidates(address: &str) -> Vec<Arc<Launch>> {
    let Some(_activity) = admission::enter() else {
        return Vec::new();
    };
    expire();
    let mut pending = PENDING.lock();
    let (encrypted, mut plaintext): (Vec<_>, Vec<_>) = pending
        .launches
        .iter()
        .filter(|launch| {
            launch.session.rtsp_encrypted || launch.session.rtsp_source_address == address
        })
        .cloned()
        .partition(|launch| launch.session.rtsp_encrypted);
    if plaintext.len() > 1 {
        pending.plaintext_warning =
            "Plaintext RTSP source-address routing became ambiguous; rejecting transport.".into();
        error!("{}", pending.plaintext_warning);
        return Vec::new();
    }
    plaintext.extend(encrypted);
    plaintext
}

/// Without expiring, a launch that timed out may still count: expiry reenters owner callbacks
pub fn has_pending_or_starting(expires: bool) -> bool {
    if expires {
        expire();
    }
    let is_pending = !PENDING.lock().launches.is_empty();
    is_pending || is_starting()
}

/// Whether a launch is pending, or a session exists or tears down
pub fn has_activity(expires: bool) -> bool {
    has_pending_or_starting(expires)
        || count_sessions() > 0
        || runtime::RUNNING.load(Ordering::Acquire) != 0
        || runtime::is_tearing_down()
}

fn update_pending_hdr() {
    let is_pending = PENDING
        .lock()
        .launches
        .iter()
        .any(|launch| launch.session.is_hdr_requested());
    set_hdr_pending(is_pending);
}

pub fn set_hdr_pending(is_pending: bool) {
    update_sessions(|sessions| sessions.is_hdr_pending = is_pending);
}

/// Changes the sessions, and tells the Vulkan layer whether any is HDR now
fn update_sessions<R>(update: impl FnOnce(&mut Sessions) -> R) -> R {
    let mut sessions = SESSIONS.lock();
    let result = update(&mut sessions);
    #[cfg(windows)]
    {
        let is_active = settings::get().video.dd.vulkan_hdr_layer
            && (sessions.is_hdr_pending
                || sessions.list.iter().any(|session| session.config.is_hdr()));
        drop(sessions);
        vulkan_layer::set_active(is_active);
    }
    result
}

/// The client of the launch connected its control stream
pub fn clear_attached(id: u32) {
    let Some(_activity) = admission::enter() else {
        return;
    };
    let attached = take_pending(|launch| launch.session.id == id);
    if attached.is_empty() {
        return;
    }
    for launch in &attached {
        launch.release_holds();
    }
    update_pending_hdr();
    // The gate's holder may be joining a session, which this thread has to end
    if let Some(worker) = &*WORKER.lock() {
        let _ = worker.send(Job::Attach(attached));
    }
}

fn finish_attached(launches: &[Arc<Launch>]) {
    let Some(_activity) = admission::enter() else {
        return;
    };
    let _cleanup = reserve_cleanup();
    let _lifecycle = Lifecycle::lock();
    for launch in launches {
        end_pending(launch, "rtsp_launch_attached", || {});
    }
    forget_abandoned_display();
}

/// The caller holds the lifecycle gate
fn end_pending(launch: &Launch, reason: &str, update_hdr: impl FnOnce()) {
    launch.release_holds();
    launch.abandon_monitor();
    let virtual_display = launch.session.virtual_display_guid_bytes;
    *ABANDONED_DISPLAY.lock() = virtual_display;
    update_hdr();
    runtime::finalize(
        reason,
        Finalize {
            virtual_display,
            ..Default::default()
        },
    );
}

fn forget_abandoned_display() {
    if !is_starting() {
        *ABANDONED_DISPLAY.lock() = [0; 16];
    }
}

fn cancel_pending() {
    let _cleanup = reserve_cleanup();
    let _lifecycle = Lifecycle::lock();
    for launch in take_pending(|_| true) {
        let session = &launch.session;
        end_pending(&launch, "rtsp_sessions_terminated", || {
            if session.role == Role::Input {
                launch::notify_input_lost(&session.client_uuid, session.role_generation);
            }
        });
    }
    set_hdr_pending(false);
    forget_abandoned_display();
}

pub fn count_sessions() -> usize {
    SESSIONS.lock().list.len()
}

/// Joining outside the lock lets each session serialize only its final ownership change
fn end_sessions(
    matches: impl Fn(&Session) -> bool,
    stop: impl Fn(&Session),
    holds_lifecycle: bool,
) -> bool {
    let ended: Vec<_> = update_sessions(|sessions| {
        sessions
            .list
            .extract_if(.., |session| matches(session))
            .collect()
    });
    for session in &ended {
        stop(session);
        session.join(holds_lifecycle);
    }
    !ended.is_empty()
}

/// Joins the sessions that stopped
pub fn reap_sessions() {
    if let Some(_activity) = admission::enter() {
        end_sessions(|session| !session.is_running(), |_| {}, false);
    }
}

/// Whether any session still streams, once the stopped ones ended
pub fn has_sessions() -> bool {
    reap_sessions();
    count_sessions() > 0
}

pub fn terminate_all(preserves_pending: bool) {
    let Some(_activity) = admission::enter() else {
        return;
    };
    if !preserves_pending {
        cancel_pending();
    }
    set_hdr_pending(false);
    end_sessions(|_| true, |session| session.stop(false), false);
}

pub fn list_sessions() -> Vec<Value> {
    let sessions = SESSIONS.lock();
    sessions.list.iter().map(|session| session.describe()).collect()
}

fn has_matching(client: &str, matches: impl Fn(&Session) -> bool) -> bool {
    !client.is_empty()
        && SESSIONS
            .lock()
            .list
            .iter()
            .any(|session| session.launch.session.client_uuid == client && matches(session))
}

pub fn has_running_video(client: &str) -> bool {
    has_matching(client, Session::has_running_video)
}

pub fn has_session(client: &str) -> bool {
    reap_sessions();
    has_matching(client, |_| true)
}

/// Returns how many sessions of the client, or of all with an empty one, now stream at the bitrate
pub fn set_bitrate(client: &str, kbps: i32) -> i32 {
    if kbps <= 0 {
        return 0;
    }
    let sessions = SESSIONS.lock();
    let mut count = 0;
    for session in &sessions.list {
        if client.is_empty() || session.launch.session.get_device_uuid() == client {
            session.set_bitrate(kbps);
            count += 1;
        }
    }
    count
}

/// Returns how many of the client's desk streams have the size now
#[cfg(windows)]
pub fn resize_desks(client: &str, width: i32, height: i32) -> i32 {
    if client.is_empty() || width <= 0 || height <= 0 {
        return 0;
    }
    let sessions = SESSIONS.lock();
    let resized = |session: &&Arc<Session>| session.resize_desk(client, width, height);
    sessions.list.iter().filter(resized).count() as i32
}

/// Ends the client's sessions and pending launches. Returns whether there were any and the
/// generations of the Remote Input launches among them.
pub fn disconnect_client(client: &str, graceful: bool) -> (bool, Vec<u64>) {
    reap_sessions();
    let Some(_activity) = admission::enter() else {
        return Default::default();
    };
    if client.is_empty() {
        return Default::default();
    }
    let pending = take_pending(|launch| launch.session.client_uuid == client);
    for launch in &pending {
        launch.release_holds();
    }
    let disconnected = end_sessions(
        |session| session.launch.session.client_uuid == client,
        |session| {
            session.mark_client_disconnected();
            session.stop(graceful);
        },
        false,
    );
    for launch in &pending {
        launch.queue_monitor_abandonment();
    }
    if disconnected {
        clients::mark_seen(client);
    }
    let input_generations = pending
        .iter()
        .filter(|launch| launch.session.role == Role::Input)
        .map(|launch| launch.session.role_generation)
        .collect();
    (disconnected || !pending.is_empty(), input_generations)
}

/// Ends the role's sessions and pending launches: the client's generation, or all without one. The
/// caller holds the lifecycle gate.
pub fn disconnect_role(role: Role, client: Option<(&str, u64)>) -> bool {
    let Some(_activity) = admission::enter() else {
        return false;
    };
    let matches = |session: &LaunchSession, uuid: &str| {
        session.role == role
            && client.is_none_or(|(client, generation)| {
                uuid == client && session.role_generation == generation
            })
    };
    let pending = take_pending(|launch| matches(&launch.session, &launch.session.client_uuid));
    for launch in &pending {
        launch.release_holds();
    }
    let disconnected = end_sessions(
        |session| {
            let session = &session.launch.session;
            matches(session, session.get_device_uuid())
        },
        |session| session.stop(false),
        true,
    );
    if !pending.is_empty() {
        let virtual_display = pending
            .iter()
            .map(|launch| launch.session.virtual_display_guid_bytes)
            .rfind(|guid| *guid != [0; 16])
            .unwrap_or_default();
        runtime::finalize(
            "rtsp_remote_role_pending_disconnect",
            Finalize {
                virtual_display,
                ..Default::default()
            },
        );
    }
    disconnected || !pending.is_empty()
}

/// Custom surround parameters: the channels, streams and coupled streams, then the mapping, a
/// digit each
fn apply_surround_params(audio: &mut audio::Config, params: &str) {
    if audio.channels == 2 || params.len() <= 3 {
        return;
    }
    let digits: Vec<u8> = params.bytes().map(|c| c.wrapping_sub(b'0')).collect();
    let (channels, streams, coupled) = (digits[0], digits[1], digits[2]);
    let mapping = &digits[3..];
    if matches!(channels, 6 | 8)
        && i32::from(channels) == audio.channels
        && streams.checked_add(coupled) == Some(channels)
        && mapping.len() == usize::from(channels)
        && mapping.iter().all(|index| *index < channels)
    {
        audio.custom_streams = streams.into();
        audio.custom_coupled_streams = coupled.into();
        audio.custom_mapping[..mapping.len()].copy_from_slice(mapping);
    }
}

/// Queues the start of the launch's session and replies once it's done
pub fn announce(
    launch: &Arc<Launch>,
    announce: Announce,
    peer_address: &str,
    local_address: IpAddr,
    reply: Reply,
) {
    // Before anything else: the host's shortcut may clear this launch before it's queued
    let ticket = admission::get_ticket();
    let (config, audio_codec) = match create_config(launch, announce, peer_address, local_address) {
        Ok(config) => config,
        Err(status) => {
            let _ = reply.send((status, None));
            return;
        }
    };
    let startup = Job::Start(Box::new(Startup {
        launch: launch.clone(),
        config,
        audio_codec,
        peer_address: peer_address.into(),
        reply,
        reservation: Reservation::new(ticket),
    }));
    let queued = match &*WORKER.lock() {
        Some(worker) => worker.send(startup).map_err(|e| e.0),
        None => Err(startup),
    };
    if let Err(Job::Start(startup)) = queued {
        error!("Failed to queue RTSP ANNOUNCE startup task: RTSP server is stopping");
        let _ = startup.reply.send((500, None));
    }
}

/// The session's configuration and audio codec, or the status that rejects it
fn create_config(
    launch: &Launch,
    mut announce: Announce,
    peer_address: &str,
    local_address: IpAddr,
) -> Result<(Config, &'static str), u16> {
    let options = &launch.session;
    let settings = settings::get();
    let modes = video::get_modes();

    let mut audio = audio::Config {
        channels: announce.audio_channels,
        packet_duration: announce.audio_packet_duration,
        high_quality: announce.audio_high_quality,
        host_audio: options.host_audio,
        continuous: options.continuous_audio,
        ..Default::default()
    };
    apply_surround_params(&mut audio, &options.surround_params);
    // Select Dolby only when ANNOUNCE accepts the exact codec offered in DESCRIBE.
    let offer = *launch.offered_audio_codec.lock();
    let is_accepted = !offer.is_empty() && announce.audio_codec_accept == offer;
    let is_available = matches!(offer, "AC3" | "EAC3") && audio::has_dolby(offer == "EAC3");
    // Once a client has explicitly accepted an advertised codec, do not silently
    // change the negotiated codec if its encoder or requested channel layout is unsupported.
    if is_accepted && !(is_available && matches!(audio.channels, 2 | 6)) {
        error!("Client accepted a Dolby codec that cannot be provided for the requested stream");
        return Err(400);
    }
    let audio_codec = audio.set_codec(
        if is_accepted { offer } else { "" },
        settings.audio.high_quality_audio,
    );
    let format = settings.audio.format.to_str();
    if format != "opus" && offer.is_empty() {
        warn!(
            "Dolby audio format [{format}] was selected, but its FFmpeg encoder is unavailable; using Opus"
        );
    } else if !offer.is_empty() && !is_accepted {
        info!("Client did not accept {offer}; falling back to Opus");
    }
    if audio.continuous {
        info!("Client requested continuous audio");
    }
    if options.client_vrr_requested {
        info!("Client requested VRR low-latency stream policy");
    }

    let is_pyrowave = announce.video_format == session::PYROWAVE;
    // The adaptive parity attribute or the record framing feature selects record framing; other
    // PyroWave clients get length-prefixed frames
    let is_length_prefixed = is_pyrowave
        && !announce.pyrowave_adaptive_fec
        && announce
            .pyrowave_features
            .is_none_or(|features| features & 1 == 0);
    if is_pyrowave {
        info!(
            "Client requested PyroWave: framing={}, features={}, adaptiveFec={}, packetSize={}",
            if is_length_prefixed {
                "length-prefixed"
            } else {
                "records"
            },
            announce.pyrowave_features.unwrap_or(0),
            if announce.pyrowave_adaptive_fec {
                "sent"
            } else {
                "absent"
            },
            announce.packet_size
        );
    }

    let supports_10bit = match announce.video_format {
        1 => modes.hevc >= 3,
        2 => modes.av1 >= 3,
        session::PYROWAVE => modes.pyrowave >= 2,
        _ => false,
    };
    let mut prefers_sdr_10bit = false;
    if options.enable_hdr && options.prefer_sdr_10bit && !options.force_sdr {
        if supports_10bit {
            info!(
                "Client requested HDR, but 10-bit SDR is enabled for it; encoding Main10 without HDR"
            );
            announce.dynamic_range = 1;
            prefers_sdr_10bit = true;
        } else {
            announce.dynamic_range = 0;
            info!(
                "10-bit SDR is enabled for this client, but Main10 is unavailable; using 8-bit SDR encode"
            );
        }
    } else if announce.dynamic_range == 0 && options.enable_hdr && supports_10bit && !is_pyrowave {
        // A PyroWave bitstream does not carry its bit depth: the client sizes its planes
        // from the profile it negotiated, so never upgrade an 8-bit PyroWave request.
        info!("RTSP ANNOUNCE requested SDR while launch HDR is enabled; using HDR 10-bit encode");
        announce.dynamic_range = 1;
    }
    // Keep the stream in a TrueHDR-capable HDR pipeline for the whole session. The
    // per-frame RTX HDR runtime still bypasses conversion while the foreground is
    // desktop or any non-matching app, so we can turn RTX HDR off without changing
    // WGC capture format or reinitializing the encoder.
    let is_rtx_hdr_active = launch::is_rtx_hdr_enabled()
        && (cfg!(windows) || option_env!("TRUEHDR_RUNTIME_DIR").is_some() || !is_pyrowave)
        && announce.dynamic_range > 0
        && !prefers_sdr_10bit
        && !options.force_sdr;

    let mut configured = announce.configured_bitrate_kbps;
    if is_pyrowave && cfg!(any(windows, target_os = "linux")) {
        let host = peer_address
            .parse()
            .ok()
            .and_then(|peer| route::find(local_address, peer))
            .map_or(0, |route| route.bps);
        let limit = match (host, announce.pyrowave_peer_link_bps) {
            (0, other) | (other, 0) => other,
            (host, client) => host.min(client),
        };
        if limit != 0 {
            let requested = if configured != 0 {
                configured
            } else {
                announce.bitrate.into()
            };
            configured = requested.min((limit / 1000) as i64);
            if configured < requested {
                warn!(
                    "PyroWave bandwidth capped at {configured} kbps for the routed wired link, including FEC and headers"
                );
            }
        }
    }

    // If the client sent a configured bitrate, we will choose the actual bitrate ourselves
    // by using FEC percentage and audio quality settings. If the calculated bitrate ends up
    // too low, we'll allow it to exceed the limits rather than reducing the encoding bitrate
    // down to nearly nothing.
    let mut requested_bitrate = announce.bitrate;
    if configured != 0 {
        debug!("Client configured bitrate is {configured} Kbps");
        // Preserve the original wire-bandwidth budget the client asked for so the
        // UI can show it alongside the post-adjustment encoder bitrate.
        requested_bitrate = configured as i32;

        // If the FEC percentage isn't too high, adjust the configured bitrate to ensure video
        // traffic doesn't exceed the user's selected bitrate when the FEC shards are included.
        // PyroWave only adds parity to its few critical packets, so it reserves its baseline parity
        // and packet overhead in the per-frame budget.
        let parity = settings.stream.fec_percentage;
        if parity <= 80 && !is_pyrowave {
            configured = (configured as f32 / (100.0 / (100 - parity) as f32)) as i64;
        }
        let audio_bitrate = i64::from(if audio.codec != 0 {
            audio.dolby_bitrate_kbps
        } else {
            (if audio.high_quality { 256 } else { 96 }) * audio.channels
        });
        if is_pyrowave {
            // Audio adds two parity packets for every four data packets. Include
            // that fixed 50% FEC cost inside PyroWave's total wire budget too.
            configured -= (audio_bitrate * 3 + 1) / 2 + 500;
            if configured <= 0 {
                warn!("PyroWave bandwidth budget cannot accommodate audio and control overhead");
                return Err(400);
            }
        } else {
            configured -= audio_bitrate.min(configured / 5);
            // Reduce it by another 500Kbps to account for A/V packet overhead and control data
            // traffic (capped at 10% reduction).
            configured -= (configured / 10).min(500);
        }
        debug!("Final adjusted video encoding bitrate is {configured} Kbps");
        announce.bitrate = configured as i32;
    }

    if announce.video_format == 1 && modes.hevc == 1 {
        warn!("HEVC is disabled, yet the client requested HEVC");
        return Err(400);
    }
    if announce.video_format == 2 && modes.av1 == 1 {
        warn!("AV1 is disabled, yet the client requested AV1");
        return Err(400);
    }
    if is_pyrowave && modes.pyrowave < 2 {
        warn!("PyroWave is disabled or unsupported, yet the client requested PyroWave");
        return Err(400);
    }
    // Check that any required encryption is enabled
    let required = SS_ENC_VIDEO | SS_ENC_AUDIO;
    if network::get_encryption_mode(peer_address) == ENCRYPTION_MODE_MANDATORY
        && announce.encryption_flags & required != required
    {
        error!("Rejecting client that cannot comply with mandatory encryption requirement");
        return Err(403);
    }

    let config = Config {
        audio,
        requested_bitrate,
        prefers_sdr_10bit,
        forces_sdr: options.force_sdr,
        is_rtx_hdr_active,
        rtx_hdr_peak_nits: settings.video.rtx_hdr.peak_brightness.clamp(400, 2000),
        is_pyrowave_length_prefixed: is_length_prefixed,
        announce,
    };
    Ok((config, audio_codec))
}

/// Runs on the only thread that starts sessions, so display and settings changes can't stall RTSP
fn run_worker(jobs: &mpsc::Receiver<Job>) {
    let mut abandoned = Vec::new();
    loop {
        let job = if abandoned.is_empty() {
            jobs.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            jobs.recv_timeout(Duration::from_millis(100))
        };
        match job {
            Ok(Job::Start(startup)) => run_startup(*startup),
            Ok(Job::Abandon(launch)) => abandoned.push(launch),
            Ok(Job::Attach(launches)) => finish_attached(&launches),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if abandoned.is_empty() || STOPPING.load(Ordering::Acquire) {
            continue;
        }
        // Refused while the host's shortcut ends the streams: a failed one doesn't reach the
        // monitors, so retry once it's over
        let ticket = admission::get_ticket();
        let Some(_admission) = admission::enter_start(ticket) else {
            continue;
        };
        let reservation = Reservation::new(ticket);
        {
            let _lifecycle = Lifecycle::lock();
            for launch in abandoned.drain(..) {
                launch.abandon_monitor();
            }
        }
        drop(reservation);
        finish_startup();
    }
}

fn run_startup(startup: Startup) {
    let Startup {
        launch,
        config,
        audio_codec,
        peer_address,
        reply,
        reservation,
    } = startup;
    let admission =
        admission::enter_start(reservation.0).filter(|_| !STOPPING.load(Ordering::Acquire));
    {
        let _lifecycle = Lifecycle::lock();
        if admission.is_some() {
            expire();
        }
        // The launch may have timed out or been canceled while this worker waited for the gate.
        // Never resurrect that stale request.
        let is_pending = PENDING
            .lock()
            .launches
            .iter()
            .any(|pending| Arc::ptr_eq(pending, &launch));
        let status = if admission.is_some() && is_pending {
            start_session(launch, config, &peer_address)
        } else {
            info!("Discarding canceled or expired RTSP startup request.");
            503
        };
        let _ = reply.send((status, (status == 200).then_some(audio_codec)));
    }
    // Before the admission is left, so the host's shortcut waits for it too
    drop(reservation);
    if admission.is_some() {
        finish_startup();
    }
}

/// The caller holds the lifecycle gate, so whoever cancels finds every started session
fn start_session(launch: Arc<Launch>, config: Config, peer_address: &str) -> u16 {
    let holds = launch.holds.lock().share();
    settings::apply_deferred();
    let _gate = settings::enter_read_gate();
    let started = panic::catch_unwind(AssertUnwindSafe(|| {
        Session::start(launch.clone(), config, holds, peer_address)
    }))
    .unwrap_or_else(|_| Err(Some("the start panicked".into())));
    match started {
        Ok(session) => {
            launch.has_session.store(true, Ordering::Release);
            let count = update_sessions(|sessions| {
                sessions.list.push(session);
                sessions.is_hdr_pending = false;
                sessions.list.len()
            });
            let client = &launch.session.client_uuid;
            if !client.is_empty() {
                clients::mark_seen(client);
            }
            info!("New streaming session started [active sessions: {count}]");
            200
        }
        Err(e) => {
            fail_start(&launch, &e);
            500
        }
    }
}

fn fail_start(launch: &Arc<Launch>, e: &StartError) {
    // Nothing can use the monitor launch anymore, while another role's client may try again
    if e.is_none() && launch.session.role == Role::Monitor {
        for launch in take_pending(|pending| std::ptr::eq(pending, &raw const **launch)) {
            launch.release_holds();
            launch.abandon_monitor();
            *ABANDONED_DISPLAY.lock() = launch.session.virtual_display_guid_bytes;
        }
    }
    set_hdr_pending(false);
    match e {
        None => error!("Failed to start a streaming session"),
        Some(e) => error!("Failed to start a streaming session: {e}"),
    }
}

fn finish_startup() {
    let _cleanup = reserve_cleanup();
    let _lifecycle = Lifecycle::lock();
    expire();
    let pending = PENDING
        .lock()
        .launches
        .first()
        .map(|launch| launch.session.virtual_display_guid_bytes);
    let virtual_display = pending.unwrap_or_else(|| *ABANDONED_DISPLAY.lock());
    runtime::finalize(
        "rtsp_startup_finished",
        Finalize {
            virtual_display,
            ..Default::default()
        },
    );
    forget_abandoned_display();
}

/// Serves RTSP and ends the stopped sessions until the server shuts down, false if it can't
#[unsafe(no_mangle)]
extern "C" fn rust_rtsp_run() -> bool {
    let server = match super::serve() {
        Ok(server) => server,
        Err(e) => {
            error!(
                "Couldn't listen on port {}: {e}",
                network::map_port(network::RTSP_PORT)
            );
            error!("Couldn't start the RTSP server");
            return false;
        }
    };
    let (sender, jobs) = mpsc::channel();
    let worker = spawn_shared("rtsp::startup", move || run_worker(&jobs));
    *WORKER.lock() = Some(sender);

    while !process::is_shutdown_requested() {
        thread::sleep(Duration::from_millis(500));
        expire();
        reap_sessions();
    }

    // The queued startups are answered while the connections still run
    STOPPING.store(true, Ordering::Release);
    drop(WORKER.lock().take());
    let _ = worker.join();
    drop(server);
    terminate_all(false);
    true
}

/// Tells Sunshine's Vulkan layer in the games that a stream is HDR
#[cfg(windows)]
mod vulkan_layer {
    use std::os::windows::io::OwnedHandle;

    use log::warn;
    use parking_lot::Mutex;
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};
    use windows::core::{PCWSTR, w};

    use crate::win;

    static EVENTS: Mutex<[Option<OwnedHandle>; 2]> = Mutex::new([None, None]);

    fn create(name: PCWSTR) -> Option<OwnedHandle> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;;GA;;;WD)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .is_ok();
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            ..Default::default()
        };
        let event = unsafe {
            CreateEventW(converted.then_some(&raw const attributes), true, false, name)
        };
        if converted {
            unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        }
        event.ok().map(win::own)
    }

    pub fn set_active(active: bool) {
        let mut events = EVENTS.lock();
        let names = [
            w!("Global\\SunshineVirtualHdrActive"),
            w!("Local\\SunshineVirtualHdrActive"),
        ];
        let mut signaled = false;
        for (event, name) in events.iter_mut().zip(names) {
            if event.is_none() {
                *event = create(name);
            }
            let Some(event) = event else {
                continue;
            };
            let event = win::borrow(event);
            signaled |= if active {
                unsafe { SetEvent(event) }
            } else {
                unsafe { ResetEvent(event) }
            }
            .is_ok();
        }
        if active && !signaled {
            warn!("Failed to signal Vulkan HDR layer streaming state.");
        }
    }
}
