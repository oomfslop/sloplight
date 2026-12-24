//! A running encoder with the converter of its images

#[cfg(any(windows, target_os = "linux"))]
use std::mem::ManuallyDrop;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use log::{debug, warn};
use log::{error, info};

#[cfg(windows)]
use super::amd;
use super::avcodec::AvcodecSession;
#[cfg(windows)]
use super::backend::AmfInput;
#[cfg(any(windows, target_os = "linux"))]
use super::backend::NvencInput;
use super::backend::{AvcodecInput, Color, Converted, Display, EncodeParams, HdrMetadata, Image};
use super::capture::TEARDOWN;
use super::client::Packet;
use super::encoder::Encoder;
use super::request::Request;
#[cfg(windows)]
use crate::amf;

/// Why there is no session. The failures were logged.
#[derive(Clone, Copy)]
pub enum Error {
    /// The stream ended or its display is opened again
    #[cfg(windows)]
    Cancelled,
    /// Another session uses the driver
    #[cfg(windows)]
    Busy,
    /// The display has no input for the encoder, or its device failed
    Input,
    Session,
    #[cfg(windows)]
    Amd(amf::Failure),
}

pub enum Input {
    Avcodec(AvcodecInput),
    #[cfg(any(windows, target_os = "linux"))]
    Nvenc(Box<dyn NvencInput>),
    #[cfg(windows)]
    Amd(Box<dyn AmfInput>),
}

impl AvcodecInput {
    pub fn initialize(&mut self, encoder: Encoder) -> bool {
        let is_ready = match self {
            Self::Memory => true,
            Self::Gpu(converter) => converter.initialize(),
        };
        if !is_ready {
            error!(
                "{}: failed to initialize the hardware encode device",
                encoder.get_name()
            );
        }
        is_ready
    }
}

/// An encoder input of a display, with the colors it converts to
pub struct SessionInput {
    pub input: Input,
    pub color: Color,
    pub hdr_metadata: Option<HdrMetadata>,
}

/// A failed teardown left the encoder in NVIDIA's driver, which has few sessions to leak
#[cfg(target_os = "linux")]
static IS_NVENC_QUARANTINED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
pub fn is_nvenc_quarantined() -> bool {
    IS_NVENC_QUARANTINED.load(Ordering::Acquire)
}

/// The metadata of a picture RTX HDR made: that of the display is for SDR
pub fn get_rtx_hdr_metadata(peak_nits: i32) -> HdrMetadata {
    let peak = peak_nits.clamp(400, 2000) as u16;
    HdrMetadata {
        primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
        white: [15635, 16450],
        max_display_luminance: peak,
        min_display_luminance: 1,
        max_content_light_level: peak,
        max_frame_average_light_level: peak / 4,
        max_full_frame_luminance: 0,
    }
}

/// The metadata to encode and tell the client. A display in SDR mode would report that of SDR,
/// which clients pass on to their screen.
pub fn get_hdr_metadata(
    display: &dyn Display,
    request: &Request,
    color: Color,
) -> Option<HdrMetadata> {
    if !color.is_hdr() {
        return None;
    }
    if request.stream.has_rtx_hdr {
        return Some(get_rtx_hdr_metadata(request.rtx_hdr_peak_nits));
    }
    let metadata = display
        .is_hdr()
        .then(|| display.get_hdr_metadata())
        .flatten();
    if metadata.is_none() {
        error!(
            "Couldn't get display hdr metadata when colorspace selection indicates it should have one"
        );
    }
    metadata
}

impl SessionInput {
    pub fn new(display: &dyn Display, encoder: Encoder, request: &Request) -> Option<Self> {
        #[cfg(target_os = "linux")]
        if encoder == Encoder::Nvenc && is_nvenc_quarantined() {
            error!(
                "NvEnc: native runtime is quarantined after an unsafe teardown; refusing to create another native session until host restart"
            );
            return None;
        }
        let stream = &request.stream;
        let is_display_hdr = display.is_hdr();
        if cfg!(target_os = "linux") && stream.has_rtx_hdr && is_display_hdr {
            error!("RTX HDR requires an SDR capture source and a CUDA/GL NVIDIA encoder on Linux.");
            return None;
        }
        let color = Color::select(request, is_display_hdr || stream.has_rtx_hdr);
        let pixels = encoder.get_pixels(stream)?;
        color.log(encoder.get_codec(stream.format));
        let hdr_metadata = get_hdr_metadata(display, request, color);
        if stream.has_rtx_hdr
            && let Some(metadata) = hdr_metadata
        {
            info!(
                "RTX HDR: synthesized HDR10 metadata (peak {} nits) for SDR source",
                metadata.max_display_luminance
            );
        }
        let params = EncodeParams {
            config: stream,
            pixels,
            color,
            hdr_metadata,
        };
        let input = match encoder {
            #[cfg(any(windows, target_os = "linux"))]
            Encoder::Nvenc => Input::Nvenc(display.create_nvenc_input(&params)?),
            #[cfg(windows)]
            Encoder::Amd => Input::Amd(display.create_amf_input(&params)?),
            _ => Input::Avcodec(display.create_avcodec_input(&params)?),
        };
        Some(Self {
            input,
            color,
            hdr_metadata,
        })
    }
}

#[cfg(any(windows, target_os = "linux"))]
pub struct NvencSession {
    input: ManuallyDrop<Box<dyn NvencInput>>,
    has_to_make_idr: bool,
    /// The encoder returned another frame than it got, so nothing it returns can be trusted
    pub has_lost_identity: bool,
}

#[cfg(any(windows, target_os = "linux"))]
impl NvencSession {
    fn new(input: Box<dyn NvencInput>) -> Option<Self> {
        let mut session = Self {
            input: ManuallyDrop::new(input),
            has_to_make_idr: false,
            has_lost_identity: false,
        };
        session.input.initialize().then_some(session)
    }

    fn encode(
        &mut self,
        frame: i64,
        captured_at: Option<Instant>,
        processed_at: Option<Instant>,
        send: &mut dyn FnMut(Packet),
    ) -> bool {
        let has_to_make_idr = std::mem::take(&mut self.has_to_make_idr);
        let mut packet = None;
        if !self.has_lost_identity {
            self.input.get_encoder().encode(
                frame as u64,
                has_to_make_idr,
                |data, index, is_idr, is_after_invalidation| {
                    packet = Some(Packet {
                        is_after_invalidation,
                        captured_at,
                        processed_at,
                        ..Packet::new(data.to_vec(), index as i64, is_idr)
                    });
                },
            );
        }
        if let Some(wrong) = packet.as_ref().filter(|packet| packet.frame != frame) {
            error!(
                "NvEnc: refusing output with frame index {} for submitted frame {frame}",
                wrong.frame
            );
            self.has_lost_identity = true;
            packet = None;
        }
        let Some(packet) = packet else {
            error!("NvENC returned empty packet");
            return false;
        };
        send(packet);
        true
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Drop for NvencSession {
    fn drop(&mut self) {
        if self.input.close() {
            unsafe { ManuallyDrop::drop(&mut self.input) };
            return;
        }
        #[cfg(target_os = "linux")]
        IS_NVENC_QUARANTINED.store(true, Ordering::Release);
        error!(
            "NvEnc: encoder teardown failed; quarantining native NVENC and the complete device until process exit"
        );
    }
}

/// The encoder holds frames back, so what it returns is of an earlier one
#[cfg(windows)]
pub struct AmdSession {
    input: Box<dyn AmfInput>,
    has_to_make_idr: bool,
    /// Whether an image was converted that wasn't encoded yet
    has_fresh_image: bool,
    is_last_accepted: bool,
    pub last_accepted_at: Option<Instant>,
    /// The frames held back are of one that was only encoded to get others out
    is_tail_repeated: bool,
    last_frame: Option<u64>,
    /// When the pictures of the last frames were captured and got to the server
    times: Box<[(u64, Option<Instant>, Option<Instant>); 256]>,
}

#[cfg(windows)]
impl AmdSession {
    pub fn new(input: Box<dyn AmfInput>) -> Self {
        Self {
            input,
            has_to_make_idr: false,
            has_fresh_image: false,
            is_last_accepted: true,
            last_accepted_at: None,
            is_tail_repeated: false,
            last_frame: None,
            times: Box::new([(0, None, None); 256]),
        }
    }

    fn send(&mut self, output: amf::Output, submitted: i64, send: &mut dyn FnMut(Packet)) -> bool {
        if output.fatal {
            return false;
        }
        for frame in output.frames {
            if frame.data.is_empty() {
                continue;
            }
            if self.last_frame.is_some_and(|last| frame.index <= last) {
                warn!(
                    "AMF emitted frame index regression: {} (submitted {submitted})",
                    frame.index
                );
            }
            self.last_frame = Some(frame.index);
            let slot = &mut self.times[frame.index as usize % 256];
            let (captured_at, processed_at) = if slot.0 == frame.index {
                (slot.1.take(), slot.2.take())
            } else {
                (None, None)
            };
            send(Packet {
                is_after_invalidation: frame.after_rfi,
                captured_at,
                processed_at,
                ..Packet::new(frame.data, frame.index as i64, frame.idr)
            });
        }
        true
    }

    fn encode(
        &mut self,
        frame: i64,
        captured_at: Option<Instant>,
        processed_at: Option<Instant>,
        send: &mut dyn FnMut(Packet),
    ) -> bool {
        // Output can complete just before a new image is encoded, and then takes the place of
        // it: the image is tried once more
        for _ in 0..2 {
            let index = frame as u64;
            self.times[index as usize % 256] = (index, captured_at, processed_at);
            let is_new = self.has_fresh_image || self.has_to_make_idr;
            let output = self.input.get_encoder().encode(index, self.has_to_make_idr);
            let has_output = !output.frames.is_empty();
            self.is_last_accepted = output.accepted_at.is_some();
            if self.is_last_accepted {
                self.last_accepted_at = output.accepted_at;
                self.has_to_make_idr = false;
                self.has_fresh_image = false;
                self.is_tail_repeated = !is_new;
            } else {
                self.times[index as usize % 256] = (0, None, None);
            }
            if !self.send(output, frame, send) {
                error!("AMF encoder entered an unrecoverable state, requesting reinit");
                return false;
            }
            if self.is_last_accepted || !has_output || !self.has_fresh_image {
                break;
            }
        }
        true
    }

    /// Whether another frame has to be encoded to get the last ones out
    pub fn has_tail(&mut self) -> bool {
        !self.is_tail_repeated && self.input.get_encoder().has_retained_tail()
    }

    pub fn has_output_due(&mut self) -> bool {
        self.input.get_encoder().has_output_due()
    }

    /// Sends what is encoded within the time, false if the encoder failed
    pub fn drain(
        &mut self,
        timeout: Duration,
        submitted: i64,
        send: &mut dyn FnMut(Packet),
    ) -> bool {
        let encoder = self.input.get_encoder();
        if timeout.is_zero() && !encoder.has_completed_output() {
            return true;
        }
        let output = encoder.drain_output(timeout);
        self.send(output, submitted, send)
    }
}

pub enum Session {
    Avcodec(AvcodecSession),
    #[cfg(any(windows, target_os = "linux"))]
    Nvenc(NvencSession),
    #[cfg(windows)]
    Amd(AmdSession),
}

impl Session {
    /// Makes a session, but not one of FFmpeg's AMD encoder. The images are of the display.
    pub fn new(
        display: &dyn Display,
        encoder: Encoder,
        request: &Request,
        input: SessionInput,
        _deadline: Instant,
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, Error> {
        let SessionInput {
            input,
            color,
            hdr_metadata,
        } = input;
        match input {
            Input::Avcodec(mut input) => {
                if !input.initialize(encoder) {
                    return Err(Error::Input);
                }
                let geometry = display.get_geometry();
                AvcodecSession::new(
                    Some(display),
                    encoder,
                    request,
                    (geometry.width, geometry.height),
                    input,
                    color,
                    hdr_metadata.as_ref(),
                )
                .map(Session::Avcodec)
                .ok_or(Error::Session)
            }
            #[cfg(any(windows, target_os = "linux"))]
            Input::Nvenc(input) => NvencSession::new(input)
                .map(Session::Nvenc)
                .ok_or(Error::Session),
            #[cfg(windows)]
            Input::Amd(input) => amd::create_native(
                input,
                hdr_metadata,
                color.is_hdr(),
                _deadline,
                _is_cancelled,
            )
            .map(Session::Amd),
        }
    }

    pub fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        match self {
            Session::Avcodec(session) => session.convert(image),
            #[cfg(any(windows, target_os = "linux"))]
            Session::Nvenc(session) => session.input.convert(image),
            #[cfg(windows)]
            Session::Amd(session) => {
                let converted = session.input.convert(image)?;
                session.has_fresh_image |= !converted.is_repeat;
                Some(converted)
            }
        }
    }

    pub fn request_idr(&mut self) {
        match self {
            Session::Avcodec(session) => session.request_idr(),
            #[cfg(any(windows, target_os = "linux"))]
            Session::Nvenc(session) => session.has_to_make_idr = true,
            #[cfg(windows)]
            Session::Amd(session) => session.has_to_make_idr = true,
        }
    }

    /// Sends the encoded frames, false if the encoder failed
    pub fn encode(
        &mut self,
        frame: i64,
        captured_at: Option<Instant>,
        processed_at: Option<Instant>,
        send: &mut dyn FnMut(Packet),
    ) -> bool {
        match self {
            Session::Avcodec(session) => {
                let is_encoded = session.encode(frame, captured_at, processed_at, send);
                session.request_normal();
                is_encoded
            }
            #[cfg(any(windows, target_os = "linux"))]
            Session::Nvenc(session) => session.encode(frame, captured_at, processed_at, send),
            #[cfg(windows)]
            Session::Amd(session) => session.encode(frame, captured_at, processed_at, send),
        }
    }

    /// False if the next frame has to be an IDR frame, which was requested
    pub fn invalidate_references(&mut self, _first: i64, _last: i64) -> bool {
        let is_invalidated = match self {
            Session::Avcodec(_) => {
                error!("Encoder doesn't support reference frame invalidation");
                false
            }
            #[cfg(any(windows, target_os = "linux"))]
            Session::Nvenc(session) => session
                .input
                .get_encoder()
                .invalidate(_first as u64, _last as u64),
            #[cfg(windows)]
            Session::Amd(session) => session
                .input
                .get_encoder()
                .invalidate(_first as u64, _last as u64),
        };
        if !is_invalidated {
            self.request_idr();
        }
        is_invalidated
    }

    /// False if the session has to be made again for it
    pub fn set_bitrate(&mut self, _kbps: i32) -> bool {
        match self {
            Session::Avcodec(_) => false,
            #[cfg(any(windows, target_os = "linux"))]
            Session::Nvenc(session) => session.input.get_encoder().set_bitrate(_kbps),
            #[cfg(windows)]
            Session::Amd(session) => session.input.get_encoder().set_bitrate(_kbps),
        }
    }

    pub fn set_hdr_metadata(&mut self, metadata: &HdrMetadata) {
        match self {
            Session::Avcodec(session) => session.set_hdr_metadata(metadata),
            #[cfg(any(windows, target_os = "linux"))]
            Session::Nvenc(session) => session.input.get_encoder().set_hdr_metadata(*metadata),
            #[cfg(windows)]
            Session::Amd(session) => {
                if !session
                    .input
                    .get_encoder()
                    .set_hdr_metadata(Some(&metadata.into()))
                {
                    warn!(
                        "AMF: failed to update live HDR mastering metadata; the bitstream keeps the previous values"
                    );
                }
            }
        }
    }

    /// Whether the encoder took the last frame
    pub fn is_last_accepted(&self) -> bool {
        match self {
            #[cfg(windows)]
            Session::Amd(session) => session.is_last_accepted,
            _ => true,
        }
    }

    /// Whether the frames encoded so far gave any output
    pub fn has_output(&self) -> bool {
        match self {
            #[cfg(windows)]
            Session::Amd(session) => session.last_frame.is_some(),
            _ => true,
        }
    }
}

/// Drops the session, then the display. `is_ordered` waits for the driver, for the images the
/// session has open to be freed after it.
pub fn destroy(session: Session, display: Arc<dyn Display>, encoder: Encoder, is_ordered: bool) {
    #[cfg(target_os = "linux")]
    if encoder.is_bound_to_thread() {
        let _teardown = TEARDOWN.lock();
        drop(session);
        return;
    }
    #[cfg(windows)]
    if encoder.has_async_teardown() {
        let name = if encoder == Encoder::AmdFfmpeg {
            "FFmpeg AMF"
        } else {
            "native AMF"
        };
        if !is_ordered {
            let teardown = thread::Builder::new().spawn(move || {
                info!("Starting async encoder teardown");
                if encoder.is_amd() {
                    amd::destroy(session, display, &format!("async {name}"));
                } else {
                    let _teardown = TEARDOWN.lock();
                    drop(session);
                    drop(display);
                }
                info!("Async encoder teardown complete");
            });
            if let Err(e) = teardown {
                error!("Couldn't start the encoder teardown: {e}");
            }
            return;
        }
        debug!("Using synchronous encoder teardown during shutdown or capture reinit");
        if encoder.is_amd() {
            amd::destroy(session, display, name);
            return;
        }
    }
    let _ = (encoder, is_ordered);
    #[cfg(any(windows, target_os = "linux"))]
    if let Session::Nvenc(session) = session {
        // Its calls into the driver have timeouts, and the images must not be freed before
        let _teardown = TEARDOWN.lock();
        drop(session);
        return;
    }
    destroy_with_timeout(session, display);
}

/// Drops the session on another thread, which is abandoned if the driver hangs
pub fn destroy_with_timeout(session: Session, display: Arc<dyn Display>) {
    let has_completed = run_with_timeout(move || {
        let _teardown = TEARDOWN.lock();
        drop(session);
        drop(display);
    });
    if !has_completed {
        error!(
            "Encoder teardown did not finish within 5 seconds; abandoning the session to keep the stream host alive"
        );
    }
}

/// Runs what can hang in a driver on another thread, false if it took longer than 5 seconds. It
/// goes on then.
pub fn run_with_timeout(work: impl FnOnce() + Send + 'static) -> bool {
    let (done, is_done) = mpsc::channel::<()>();
    let worker = thread::Builder::new().spawn(move || {
        let _done = done;
        work();
    });
    let Ok(worker) = worker else {
        // Dropped what the work owns on this thread
        return true;
    };
    if is_done.recv_timeout(Duration::from_secs(5)) == Err(mpsc::RecvTimeoutError::Timeout) {
        return false;
    }
    let _ = worker.join();
    true
}
