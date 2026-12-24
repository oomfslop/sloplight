//! Encodes what is captured for a client

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(any(windows, target_os = "linux"))]
use log::warn;
use log::{debug, error, info};

use super::backend::{Converted, Frame, HdrMetadata, VideoFormat};
use super::capture::Subscription;
use super::client::Client;
#[cfg(windows)]
use super::client::Packet;
use super::encoder;
#[cfg(any(windows, target_os = "linux"))]
use super::encoder::Encoder;
use super::request::{Request, Source};
use super::session::{self, Error, Session, SessionInput, get_rtx_hdr_metadata};
use super::source::OpenDisplay;
#[cfg(windows)]
use super::{amd, amd::Fallback};
use super::{cpp, pyrowave, sync};
#[cfg(windows)]
use crate::rtx_hdr;
use crate::settings;
use crate::value_tracker::Tracker;

/// What outlives the encoders of a stream
pub struct Stream {
    pub client: Arc<Client>,
    pub request: Request,
    /// The number of the next frame
    pub frame: i64,
    /// Asked for but not encoded yet
    pub needs_idr: bool,
    /// The last one told the client. Some switch their screen to another mode for each.
    hdr_mode: Option<Option<HdrMetadata>>,
    /// The last change of RTX HDR's peak
    seen_peak: u32,
    /// A changed peak and when it changed
    pending_peak: Option<(i32, Instant)>,
    encode_time: Tracker,
}

impl Stream {
    pub fn new(client: Arc<Client>, request: Request) -> Self {
        Self {
            client,
            request,
            frame: 1,
            needs_idr: true,
            hdr_mode: None,
            seen_peak: 0,
            pending_peak: None,
            encode_time: Tracker::new("Video encode call duration", "ms"),
        }
    }

    pub fn set_hdr_mode(&mut self, metadata: Option<HdrMetadata>) {
        if self.hdr_mode != Some(metadata) {
            self.hdr_mode = Some(metadata);
            self.client.set_hdr_mode(metadata.as_ref());
        }
    }

    /// The metadata for a new peak of RTX HDR once its slider is left alone
    pub fn update_rtx_hdr_peak(&mut self) -> Option<HdrMetadata> {
        if !self.request.stream.has_rtx_hdr {
            return None;
        }
        #[cfg(windows)]
        let (change, peak) = {
            let peak = rtx_hdr::get_live_peak();
            (peak.generation, peak.nits)
        };
        #[cfg(target_os = "linux")]
        let (change, peak) = cpp::get_rtx_hdr_peak();
        #[cfg(target_os = "macos")]
        let (change, peak) = (0, 0);
        if change == 0 {
            return None;
        }
        if change != self.seen_peak {
            self.seen_peak = change;
            let peak = peak.clamp(400, 2000);
            if self.pending_peak.is_none_or(|(pending, _)| pending != peak) {
                self.pending_peak = Some((peak, Instant::now()));
            }
        }
        self.pending_peak
            .filter(|(_, since)| since.elapsed() >= Duration::from_millis(250))?;
        let (peak, _) = self.pending_peak.take()?;
        if peak == self.request.rtx_hdr_peak_nits {
            return None;
        }
        self.request.rtx_hdr_peak_nits = peak;
        let metadata = get_rtx_hdr_metadata(peak);
        self.set_hdr_mode(Some(metadata));
        info!("RTX HDR: updated live HDR10 metadata to peak {peak} nits; forcing IDR.");
        Some(metadata)
    }

    /// Whether the encoder has to be made again for another size
    fn take_size(&mut self) -> bool {
        let stream = &mut self.request.stream;
        let Some((width, height)) = self
            .client
            .take_size()
            .filter(|&size| size != (stream.width, stream.height))
        else {
            return false;
        };
        info!(
            "Desk resize: stream {}x{} -> {width}x{height}, encoder made again in place",
            stream.width, stream.height
        );
        (stream.width, stream.height) = (width, height);
        true
    }

    /// Encodes and sends the next frame, false if the encoder failed
    pub fn encode(
        &mut self,
        session: &mut Session,
        captured_at: Option<Instant>,
        processed_at: Option<Instant>,
    ) -> bool {
        let started = Instant::now();
        let frame = self.frame;
        self.frame += 1;
        let is_encoded = session.encode(frame, captured_at, processed_at, &mut |packet| {
            self.client.send(packet, false);
        });
        self.encode_time
            .collect(started.elapsed().as_secs_f64() * 1000.0);
        if !is_encoded {
            error!("Could not encode video packet");
        }
        is_encoded
    }
}

/// What an encoder has to do before it got a picture: only the first one of a stream encodes a
/// placeholder, for the client to see that it's alive
pub struct Bootstrap {
    encodes_placeholder: bool,
    has_picture: bool,
    pub is_placeholder: bool,
}

impl Bootstrap {
    pub fn new(is_first: bool) -> Self {
        Self {
            encodes_placeholder: is_first,
            has_picture: false,
            is_placeholder: true,
        }
    }

    #[cfg(windows)]
    pub fn has_picture(&self) -> bool {
        self.has_picture
    }

    pub fn note_input(&mut self, is_placeholder: bool) {
        self.is_placeholder = is_placeholder;
        self.has_picture |= !is_placeholder;
    }

    pub fn has_to_encode_placeholder(&self) -> bool {
        self.is_placeholder && self.encodes_placeholder && !self.has_picture
    }

    pub fn is_skipped(&self) -> bool {
        self.is_placeholder && !self.has_to_encode_placeholder()
    }

    /// Lookahead can hold the placeholder back until more frames come
    pub fn note_encoded(&mut self, session: &Session) {
        if self.is_placeholder && session.has_output() {
            self.encodes_placeholder = false;
        }
    }
}

/// The times of the picture that was converted, None for placeholders
pub fn get_times(frame: &Frame, converted: &Converted) -> (Option<Instant>, Option<Instant>) {
    if frame.is_placeholder {
        return (None, None);
    }
    (
        converted.captured_at.or(frame.captured_at),
        converted.processed_at.or(frame.processed_at),
    )
}

/// Streams to the client until it ends
pub fn run(client: Arc<Client>, request: Request) {
    struct EndGuard(Arc<Client>);
    impl Drop for EndGuard {
        fn drop(&mut self) {
            self.0.shut_down();
        }
    }
    let _end = EndGuard(client.clone());
    let Some(encoder) = encoder::get_chosen() else {
        error!("No encoder available for capture");
        return;
    };
    if !encoder.is_parallel()
        && request.source == Source::ActiveOutput
        && request.stream.format != VideoFormat::Pyrowave
    {
        sync::run(Stream::new(client, request));
        return;
    }
    let Some(subscription) = Subscription::start(&request, &client, encoder.get_memory()) else {
        return;
    };
    let mut stream = Stream::new(client, request);
    cpp::set_thread_priority(false);
    let mut attempts = Attempts::default();
    while !stream.client.is_shut_down() && subscription.frames.is_running() {
        if subscription.is_reopening() {
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        let Some(opened) = subscription.wait_for_display() else {
            continue;
        };
        stream.take_size();
        let goes_on = if stream.request.stream.format == VideoFormat::Pyrowave {
            pyrowave::run(&mut stream, &subscription, &opened)
        } else {
            run_encoder(&mut stream, &subscription, opened, &mut attempts)
        };
        if !goes_on {
            break;
        }
    }
    // Before the subscription ends, which can wait for the capture
    stream.client.shut_down();
}

/// How often an encoder failed in a row
#[derive(Default)]
struct Attempts {
    #[cfg(target_os = "linux")]
    failed_starts: u32,
    #[cfg(windows)]
    failed_runs: u32,
    #[cfg(windows)]
    fallback: Fallback,
}

#[cfg(target_os = "linux")]
impl Attempts {
    /// Waits before another try, false after three
    fn wait(&mut self, encoder: &str) -> bool {
        self.failed_starts += 1;
        if self.failed_starts >= 3 {
            error!(
                "{encoder}: initialization failed 3 times; ending the stream without changing encoder implementations"
            );
            return false;
        }
        let delay = 100 << (self.failed_starts - 1);
        warn!("{encoder}: initialization failed; retrying in {delay}ms");
        thread::sleep(Duration::from_millis(delay));
        true
    }
}

enum Outcome {
    /// Shut down, or something changed that needs another encoder or display
    Done,
    /// The frames don't fit the ones they were made for any more
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    LostIdentity,
    Failed,
}

/// Makes an encoder and runs it until it has to be made again, false to end the stream
fn run_encoder(
    stream: &mut Stream,
    subscription: &Subscription,
    opened: OpenDisplay,
    #[cfg_attr(target_os = "macos", allow(unused_variables))] attempts: &mut Attempts,
) -> bool {
    #[allow(unused_mut)]
    let Some(mut encoder) = encoder::get_chosen() else {
        error!("No encoder available for async capture");
        return false;
    };
    #[cfg(windows)]
    if settings::get().video.encoder.to_bytes().is_empty()
        && encoder == Encoder::AmdFfmpeg
        && amd::RETRIES_NATIVE.load(std::sync::atomic::Ordering::Acquire)
    {
        encoder = Encoder::Amd;
    }
    let client = stream.client.clone();
    let is_cancelled = || {
        client.is_shut_down() || subscription.is_reopening() || !subscription.frames.is_running()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let display = &*opened.display;
    client.publish_touch_port(&opened, &stream.request.stream, true);
    let started = 'start: {
        #[cfg(windows)]
        if encoder.is_amd() {
            break 'start attempts
                .fallback
                .start(display, encoder, &stream.request, deadline, &is_cancelled)
                .map(|started| {
                    encoder = started.encoder;
                    (started.session, started.hdr_metadata)
                });
        }
        let Some(input) = SessionInput::new(display, encoder, &stream.request) else {
            break 'start Err(Error::Input);
        };
        let hdr_metadata = input.hdr_metadata;
        Session::new(
            display,
            encoder,
            &stream.request,
            input,
            deadline,
            &is_cancelled,
        )
        .map(|session| (session, hdr_metadata))
    };
    #[cfg(target_os = "linux")]
    {
        let geometry = display.get_geometry();
        let config = &stream.request.stream;
        info!(
            "Linux encoder dimensions: encoder={} capture={}x{} encoder_context={}x{} stream_fps={} requested_encoding_framerate_milli_fps={} effective_encoding_framerate_milli_fps={} result={}.",
            encoder.get_name(),
            geometry.width,
            geometry.height,
            config.width,
            config.height,
            config.framerate,
            stream.request.encoding_framerate,
            get_encoding_framerate(&stream.request),
            if started.is_ok() { "ready" } else { "failed" }
        );
    }
    let (session, hdr_metadata) = match started {
        Ok(started) => started,
        #[cfg(windows)]
        Err(Error::Cancelled) => return true,
        #[cfg(windows)]
        Err(Error::Busy) => {
            thread::sleep(Duration::from_millis(100));
            return true;
        }
        #[cfg(windows)]
        Err(Error::Amd(_)) => return false,
        #[cfg(target_os = "linux")]
        Err(_) if encoder == Encoder::Nvenc => return attempts.wait("NvEnc"),
        Err(Error::Input) => return false,
        Err(Error::Session) => {
            thread::sleep(Duration::from_millis(100));
            return true;
        }
    };

    let mut running = Running {
        stream,
        subscription,
        opened: &opened,
        session,
        bootstrap: Bootstrap::new(false),
        stats: Stats::new(),
    };
    running.bootstrap = Bootstrap::new(running.stream.frame <= 1);
    let outcome = catch_unwind(AssertUnwindSafe(|| running.run(hdr_metadata)));
    let outcome = outcome.unwrap_or_else(|_| {
        client.shut_down();
        Outcome::Failed
    });
    let session = running.session;
    if matches!(outcome, Outcome::LostIdentity) {
        // The driver can block the teardown
        client.shut_down();
    }
    #[allow(unused_mut)]
    let mut is_ordered = matches!(outcome, Outcome::LostIdentity)
        || client.is_shut_down()
        || subscription.is_reopening();
    #[cfg(windows)]
    {
        is_ordered |= matches!(outcome, Outcome::Failed) && encoder == Encoder::Amd;
    }
    session::destroy(session, opened.display, encoder, is_ordered);
    match outcome {
        Outcome::LostIdentity => {
            error!("NvEnc: ending stream after output picture identity failure");
            return false;
        }
        #[cfg(windows)]
        Outcome::Failed if encoder == Encoder::Amd => {
            if amd::is_quarantined() {
                error!(
                    "AMF: native runtime failed while quarantined; ending the stream. Host restart is required before retrying AMD encoding"
                );
                return false;
            }
            attempts.failed_runs += 1;
            if attempts.failed_runs >= 3 {
                error!(
                    "AMF: native runtime failed 3 times without a stable session; ending the stream without changing encoder implementations"
                );
                return false;
            }
            warn!(
                "AMF: native runtime failed; rebuilding the native session (attempt {} of 3)",
                attempts.failed_runs
            );
            return true;
        }
        _ => {}
    }
    #[cfg(target_os = "linux")]
    {
        attempts.failed_starts = 0;
    }
    #[cfg(windows)]
    {
        attempts.failed_runs = 0;
    }
    true
}

/// In 1/1000 fps
#[cfg(any(windows, target_os = "linux"))]
fn get_encoding_framerate(request: &Request) -> i32 {
    match request.encoding_framerate {
        framerate @ 1.. => framerate,
        _ if request.stream.framerate > 0 => request.stream.framerate * 1000,
        _ => 60000,
    }
}

/// Tells a client that is starved from one that encodes, as several can share a capture
struct Stats {
    pictures: u64,
    placeholders: u64,
    timeouts: u64,
    skipped: u64,
    converted: u64,
    repeated: u64,
    encoded: u64,
    dropped: u64,
    since: Instant,
}

impl Stats {
    fn new() -> Self {
        Self {
            pictures: 0,
            placeholders: 0,
            timeouts: 0,
            skipped: 0,
            converted: 0,
            repeated: 0,
            encoded: 0,
            dropped: 0,
            since: Instant::now(),
        }
    }
}

struct Running<'a> {
    stream: &'a mut Stream,
    subscription: &'a Subscription,
    opened: &'a OpenDisplay,
    session: Session,
    bootstrap: Bootstrap,
    stats: Stats,
}

impl Running<'_> {
    fn run(&mut self, hdr_metadata: Option<HdrMetadata>) -> Outcome {
        let display = &*self.opened.display;
        let frames = &self.subscription.frames;
        let client = self.stream.client.clone();
        {
            // Something to encode until the first picture comes
            let Some(mut image) = display.create_image() else {
                return Outcome::Failed;
            };
            if !display.fill_placeholder(&mut *image) || self.session.convert(&*image).is_none() {
                return Outcome::Failed;
            }
        }
        if client.is_shut_down() || self.subscription.is_reopening() || !frames.is_running() {
            return Outcome::Done;
        }
        self.session.request_idr();
        self.stream.set_hdr_mode(hdr_metadata);
        let idle_wait = self.get_idle_wait();

        loop {
            client.publish_touch_port(self.opened, &self.stream.request.stream, false);
            self.log_stats();
            // Also before the first packet
            if client.is_shut_down() || !frames.is_running() || self.subscription.is_reopening() {
                return Outcome::Done;
            }
            if self.stream.take_size() || !self.apply_bitrate() {
                return Outcome::Done;
            }

            let mut needs_idr = std::mem::take(&mut self.stream.needs_idr);
            while let Some((first, last)) = client.take_invalidation() {
                needs_idr |= !self.session.invalidate_references(first, last);
            }
            needs_idr |= client.take_idr_request();
            if needs_idr {
                self.session.request_idr();
            }

            if !self.send_ready_output() {
                return Outcome::Failed;
            }
            let mut times = (None, None);
            // An IDR frame doesn't wait for a picture
            if !needs_idr || frames.is_ready() {
                let mut wait = idle_wait;
                if self.bootstrap.has_to_encode_placeholder() {
                    wait = Duration::ZERO;
                }
                #[cfg(windows)]
                let Some(wait) = self.wait_for_output(wait) else {
                    return Outcome::Failed;
                };
                let frame = frames.take(wait);
                client.publish_touch_port(self.opened, &self.stream.request.stream, false);
                // The older frame before converting, which can wait for the GPU
                if !self.send_ready_output() {
                    return Outcome::Failed;
                }
                match frame {
                    Some(frame) => match self.convert(&frame, needs_idr) {
                        None => return Outcome::Failed,
                        Some(None) => continue,
                        Some(Some(converted)) => times = converted,
                    },
                    None if !frames.is_running() => return Outcome::Done,
                    None => {
                        self.stats.timeouts += 1;
                        // A desk without windows shows nothing until one opens
                        #[cfg(windows)]
                        if self.bootstrap.has_picture()
                            && !self.stream.request.stream.desk_client.is_empty()
                            && crate::desk::is_standing_by(&self.stream.request.stream.desk_client)
                        {
                            continue;
                        }
                    }
                }
            }
            if self.bootstrap.is_skipped() {
                self.stats.skipped += 1;
                continue;
            }

            if !self.stream.encode(&mut self.session, times.0, times.1) {
                #[cfg(any(windows, target_os = "linux"))]
                if let Session::Nvenc(session) = &self.session
                    && session.has_lost_identity
                {
                    return Outcome::LostIdentity;
                }
                return Outcome::Failed;
            }
            self.stats.encoded += 1;
            // Its number is skipped, which the client takes for a loss: some drops repeat until
            // something else changes, and the stream would stand still with the same one
            self.stats.dropped += u64::from(!self.session.is_last_accepted());
            self.bootstrap.note_encoded(&self.session);
            #[cfg(windows)]
            crate::host_tuning::enable_mouse_keys();
        }
    }

    /// The times of the picture, None if it was encoded before. The outer None is a failure.
    #[allow(clippy::type_complexity)]
    fn convert(
        &mut self,
        frame: &Frame,
        needs_idr: bool,
    ) -> Option<Option<(Option<Instant>, Option<Instant>)>> {
        if frame.is_placeholder {
            self.stats.placeholders += 1;
        } else {
            self.stats.pictures += 1;
            if self.bootstrap.is_placeholder {
                self.session.request_idr();
            }
        }
        let Some(converted) = self.session.convert(&*frame.image) else {
            error!("Could not convert image");
            return None;
        };
        if converted.is_repeat {
            self.stats.repeated += 1;
            // Encoded with the last picture then, without waiting for another
            self.stream.needs_idr = needs_idr;
            return Some(None);
        }
        self.stats.converted += 1;
        if let Some(metadata) = self.stream.update_rtx_hdr_peak() {
            self.session.set_hdr_metadata(&metadata);
            self.session.request_idr();
        }
        self.bootstrap.note_input(frame.is_placeholder);
        Some(Some(get_times(frame, &converted)))
    }

    /// How long a still picture isn't encoded again
    fn get_idle_wait(&self) -> Duration {
        let request = &self.stream.request;
        let minimum = settings::get().video.minimum_fps_target;
        let mut framerate = if minimum > 0.0 {
            minimum
        } else {
            f64::from(request.stream.framerate.max(1))
        };
        #[allow(unused_mut)]
        let mut is_quiet = request.is_quiet_idle;
        #[cfg(windows)]
        if !request.stream.desk_client.is_empty() {
            is_quiet |= crate::desk::get_options(&request.stream.desk_client)
                .is_some_and(|options| options.quiet_idle);
        }
        if is_quiet {
            framerate = 2.0;
        }
        info!(
            "Minimum FPS target set to ~{}fps ({:.4}ms)",
            framerate / 2.0,
            2000.0 / framerate
        );
        Duration::from_secs_f64(1.0 / framerate)
    }

    /// False if the encoder has to be made again
    fn apply_bitrate(&mut self) -> bool {
        let Some(kbps) = self.stream.client.take_bitrate() else {
            return true;
        };
        self.stream.request.stream.bitrate_kbps = kbps;
        self.stream.request.client_bitrate_kbps = kbps;
        if self.session.set_bitrate(kbps) {
            info!("Applied runtime bitrate {kbps} kbps (live)");
        } else if self.stream.frame > 1 {
            info!("Rebuilding encoder to apply runtime bitrate {kbps} kbps");
            return false;
        }
        true
    }

    /// False if the encoder failed
    fn send_ready_output(&mut self) -> bool {
        #[cfg(windows)]
        if let Session::Amd(session) = &mut self.session {
            let client = &self.stream.client;
            let is_sent =
                session.drain(Duration::ZERO, self.stream.frame, &mut |packet: Packet| {
                    client.send(packet, false);
                });
            if !is_sent {
                error!("AMF failed while delivering ready output");
            }
            return is_sent;
        }
        true
    }

    /// Sends output that is due while no picture comes, and returns how long to wait for one.
    /// None if the encoder failed.
    #[cfg(windows)]
    fn wait_for_output(&mut self, mut wait: Duration) -> Option<Duration> {
        let Session::Amd(session) = &mut self.session else {
            return Some(wait);
        };
        let started = Instant::now();
        if !wait.is_zero() {
            let deadline = started + wait.min(Duration::from_millis(32));
            while !self.subscription.frames.is_ready()
                && session.has_output_due()
                && Instant::now() < deadline
            {
                let client = &self.stream.client;
                let timeout = Duration::from_millis(1);
                if !session.drain(timeout, self.stream.frame, &mut |packet: Packet| {
                    client.send(packet, false);
                }) {
                    error!("AMF failed while delivering sparse-capture output");
                    return None;
                }
            }
            wait = wait.saturating_sub(started.elapsed());
        }
        if session.has_tail() {
            let framerate = get_encoding_framerate(&self.stream.request);
            let period = Duration::from_secs_f64(1000.0 / f64::from(framerate));
            let accepted_at = session.last_accepted_at.unwrap_or(started);
            let limit = period + Duration::from_millis(1);
            wait = wait.min(limit.saturating_sub(accepted_at.elapsed()));
        }
        Some(wait)
    }

    fn log_stats(&mut self) {
        if self.stats.since.elapsed() < Duration::from_secs(10) {
            return;
        }
        let stats = std::mem::replace(&mut self.stats, Stats::new());
        let stream = &self.stream.request.stream;
        debug!(
            "Encode loop [{:p}] {}x{}: popped_real={} popped_placeholder={} pop_timeouts={} gate_skipped={} converted={} repeated_inputs={} encoded={} dropped_submissions={} frame_nr={}",
            Arc::as_ptr(&self.stream.client),
            stream.width,
            stream.height,
            stats.pictures,
            stats.placeholders,
            stats.timeouts,
            stats.skipped,
            stats.converted,
            stats.repeated,
            stats.encoded,
            stats.dropped,
            self.stream.frame
        );
    }
}
