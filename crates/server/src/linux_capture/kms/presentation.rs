//! Capture of the managed virtual display, which announces its presentations

use std::io;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, SystemTime};

use log::{error, info};

use super::super::capability::{Capability, RaiseError, Raised};
use super::super::{
    Frames, IntervalLogger, Plane, Status, Surface, create_overshoot_logger, get_now_ns,
    timing_trace,
};
use super::helper::ExportedFrame;
use super::pacing::{RateLimiter, wait_until};
use super::uapi::{self, Request, WaitPresent};
use super::{Kms, State};

pub(super) struct Presentation {
    sequence: u64,
    last_timestamp: u64,
    /// The completed framebuffer and its presentation
    pub(super) pending_frame: Option<(Surface, u64)>,
    limiter: RateLimiter,
    /// None once the trace failed
    traced_sequence: Option<u64>,
    last_selected_sequence: Option<u64>,
    last_source_ns: Option<u64>,
    last_delivery_ns: Option<u64>,
    overshoot_logger: IntervalLogger,
    source_logger: IntervalLogger,
    delivery_logger: IntervalLogger,
    latency_logger: IntervalLogger,
}

impl Presentation {
    pub(super) fn new(interval: Duration) -> Self {
        Self {
            sequence: 0,
            last_timestamp: 0,
            pending_frame: None,
            limiter: RateLimiter::new(interval.as_nanos() as u64),
            traced_sequence: None,
            last_selected_sequence: None,
            last_source_ns: None,
            last_delivery_ns: None,
            overshoot_logger: create_overshoot_logger(),
            source_logger: IntervalLogger::new("Vibeshine DRM source presentation interval"),
            delivery_logger: IntervalLogger::new("Vibeshine DRM capture delivery interval"),
            latency_logger: IntervalLogger::new("Vibeshine DRM presentation-to-capture latency"),
        }
    }

    /// Drops what belongs to the encoder before
    pub(super) fn reset(&mut self, interval: Duration) {
        self.pending_frame = None;
        self.limiter = RateLimiter::new(interval.as_nanos() as u64);
    }

    /// Whether the presentation is one that already happened, after the last one
    fn is_valid_timestamp(&self, timestamp_ns: u64) -> bool {
        timestamp_ns != 0 && (self.last_timestamp..=get_now_ns()).contains(&timestamp_ns)
    }
}

#[derive(PartialEq, Eq)]
enum Wait {
    Changed,
    Timeout,
    Unsupported,
}

enum Export {
    Ready,
    Empty,
    Unsupported,
}

impl Kms {
    fn is_hung(&self) -> bool {
        self.latch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_hung()
    }

    /// Asks the driver, and logs why it can't if it may not
    fn send<R: Request>(&self, request: &mut R, operation: &str) -> io::Result<()> {
        let _admin = Raised::raise(Capability::SysAdmin).map_err(|e| {
            error!("Cannot {operation} because {e}");
            io::Error::from(io::ErrorKind::PermissionDenied)
        })?;
        request.send(self.card.file.as_fd())
    }

    /// `None` returns at once
    fn wait_for_presentation(&self, state: &mut Presentation, timeout: Option<Duration>) -> Wait {
        let wait = self.try_wait_for_presentation(state, timeout);
        if wait == Wait::Unsupported {
            self.is_event_driven.store(false, Ordering::Relaxed);
        }
        wait
    }

    fn try_wait_for_presentation(
        &self,
        state: &mut Presentation,
        timeout: Option<Duration>,
    ) -> Wait {
        let deadline = get_now_ns() + timeout.map_or(0, |timeout| timeout.as_nanos() as u64);
        let sleep_until = |time: u64| {
            thread::sleep(Duration::from_nanos(time.saturating_sub(get_now_ns())));
        };
        let mut retries = 0;
        let request = loop {
            let remaining = deadline.saturating_sub(get_now_ns());
            if timeout.is_some() && remaining == 0 {
                return if retries > 0 {
                    self.try_wait_for_presentation(state, None)
                } else {
                    Wait::Timeout
                };
            }
            let expected = WaitPresent {
                abi_version: uapi::ABI_VERSION,
                crtc_id: self.crtc_id,
                sequence: state.sequence,
                timeout_ms: match timeout {
                    Some(_) => remaining
                        .div_ceil(1_000_000)
                        .min(uapi::MAX_TIMEOUT_MS.into()) as u32,
                    None => 0,
                },
                ..WaitPresent::default()
            };
            let mut request = expected;
            let result = match &self.card.helper {
                Some(helper) => helper.wait(&mut request),
                None => self.send(&mut request, "wait for KMS presentation"),
            };
            match result.map_err(|e| e.raw_os_error()) {
                Ok(()) => {}
                Err(Some(libc::EINTR | libc::EAGAIN)) if timeout.is_some() => {
                    retries += 1;
                    if retries >= 4 {
                        sleep_until(deadline);
                        return self.try_wait_for_presentation(state, None);
                    }
                    sleep_until(deadline.min(get_now_ns() + (1_000_000 << (retries - 1))));
                    continue;
                }
                Err(Some(libc::EBUSY)) if timeout.is_some() => {
                    sleep_until(deadline);
                    return self.try_wait_for_presentation(state, None);
                }
                Err(_) => return Wait::Unsupported,
            }
            let WaitPresent {
                sequence,
                timestamp_ns,
                flags,
                ..
            } = request;
            if request
                != (WaitPresent {
                    sequence,
                    timestamp_ns,
                    flags,
                    ..expected
                })
            {
                return Wait::Unsupported;
            }
            break request;
        };

        let is_pending = request.flags & uapi::PRESENT_PENDING != 0;
        let observe = |is_changed| {
            self.latch
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .observe(is_changed, is_pending);
        };
        match request.flags & !uapi::PRESENT_PENDING {
            uapi::PRESENT_CHANGED if request.sequence > state.sequence => {
                let receipt_ns = get_now_ns();
                if !state.is_valid_timestamp(request.timestamp_ns) {
                    return Wait::Unsupported;
                }
                timing_trace::write(format_args!(
                    "kind=wait_response crtc={} requested_seq={} seq={} missed={} raw_ns={} receipt_ns={receipt_ns} pending={}",
                    self.crtc_id,
                    state.sequence,
                    request.sequence,
                    request.sequence - state.sequence - 1,
                    request.timestamp_ns,
                    u8::from(is_pending)
                ));
                state.sequence = request.sequence;
                state.last_timestamp = request.timestamp_ns;
                self.drain_trace(state);
                observe(true);
                Wait::Changed
            }
            uapi::PRESENT_TIMEOUT if request.sequence == state.sequence => {
                observe(false);
                if timeout.is_some() {
                    sleep_until(deadline);
                }
                Wait::Timeout
            }
            _ => Wait::Unsupported,
        }
    }

    fn export_frame(&self) -> io::Result<ExportedFrame> {
        if let Some(helper) = &self.card.helper {
            return helper.export_frame(self.crtc_id);
        }
        let mut frame = uapi::Frame {
            abi_version: uapi::ABI_VERSION,
            crtc_id: self.crtc_id,
            ..uapi::Frame::default()
        };
        self.send(&mut frame, "export a KMS presentation frame")?;
        let take = |fd: i32| (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) });
        Ok(ExportedFrame {
            frame,
            dma_bufs: frame.dma_buf_fds.map(take),
            sync_files: frame.sync_file_fds.map(take),
        })
    }

    /// Takes the newest completed framebuffer
    fn dequeue_frame(&self, state: &mut Presentation) -> Export {
        let ExportedFrame {
            frame, dma_bufs, ..
        } = match self.export_frame() {
            Ok(exported) => exported,
            Err(e) => {
                error!("Failed to export Vibeshine DRM presentation frame: {e}");
                return Export::Unsupported;
            }
        };
        if frame.abi_version != uapi::ABI_VERSION
            || frame.crtc_id != self.crtc_id
            || frame.reserved_u32 != 0
            || frame.reserved != [0; 4]
        {
            error!("Vibeshine DRM returned an invalid frame ABI response.");
            return Export::Unsupported;
        }
        if frame.flags == uapi::FRAME_EMPTY {
            let expected = uapi::Frame {
                abi_version: frame.abi_version,
                crtc_id: frame.crtc_id,
                sequence: frame.sequence,
                timestamp_ns: frame.timestamp_ns,
                flags: frame.flags,
                dma_buf_fds: [-1; 4],
                sync_file_fds: [-1; 4],
                ..uapi::Frame::default()
            };
            if frame != expected {
                error!("Vibeshine DRM returned a malformed empty frame.");
                return Export::Unsupported;
            }
            state.pending_frame = None;
            return Export::Empty;
        }
        if frame.flags != uapi::FRAME_READY
            || frame.sequence == 0
            || frame.width == 0
            || frame.height == 0
            || frame.fourcc == 0
            || !(1..=4).contains(&frame.plane_count)
        {
            error!("Vibeshine DRM returned a malformed presentation frame.");
            return Export::Unsupported;
        }
        let is_valid = (0..4).all(|plane| {
            let (dma_buf, sync_file) = (frame.dma_buf_fds[plane], frame.sync_file_fds[plane]);
            if plane < frame.plane_count as usize {
                dma_buf >= 0 && sync_file >= -1
            } else {
                (
                    dma_buf,
                    sync_file,
                    frame.pitches[plane],
                    frame.offsets[plane],
                ) == (-1, -1, 0, 0)
            }
        });
        if !is_valid {
            error!("Vibeshine DRM returned an invalid DMA-BUF plane descriptor.");
            return Export::Unsupported;
        }
        if !state.is_valid_timestamp(frame.timestamp_ns) {
            error!("Vibeshine DRM returned an invalid frame presentation timestamp.");
            return Export::Unsupported;
        }
        let mut surface = Surface {
            width: frame.width,
            height: frame.height,
            fourcc: frame.fourcc,
            modifier: frame.modifier,
            requires_direct_import: true,
            ..Surface::default()
        };
        for (id, fd) in dma_bufs.into_iter().enumerate() {
            surface.planes[id] = Plane {
                fd,
                pitch: frame.pitches[id],
                offset: frame.offsets[id],
            };
        }
        state.sequence = frame.sequence;
        state.last_timestamp = frame.timestamp_ns;
        state.pending_frame = Some((surface, frame.timestamp_ns));
        Export::Ready
    }

    pub(super) fn initialize_presentations(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut state.presentation;
        if self.wait_for_presentation(state, None) == Wait::Unsupported {
            error!(
                "The loaded vibeshine_drm module does not provide a valid presentation ABI. Rebuild and reload the module; refusing fixed-rate KMS fallback."
            );
            return false;
        }
        if !matches!(self.dequeue_frame(state), Export::Ready) {
            error!(
                "The loaded vibeshine_drm module cannot export its completed primary framebuffer; refusing KMS polling fallback."
            );
            return false;
        }
        self.is_event_driven.store(true, Ordering::Relaxed);
        self.latch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .request();
        state.traced_sequence = Some(state.sequence);
        info!(
            "Using event-driven KMS capture for Vibeshine DRM CRTC [{}].",
            self.crtc_id
        );
        let wall_ns = SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap_or_default()
            .as_nanos();
        let is_traced = timing_trace::write(format_args!(
            "kind=trace_start crtc={} seq={} raw_ns={} mono_ns={} wall_ns={wall_ns} target_interval_ns={}",
            self.crtc_id,
            state.sequence,
            state.last_timestamp,
            get_now_ns(),
            state.limiter.interval
        ));
        if is_traced {
            info!("Always-on DRM timing trace is bounded to two 128 MiB tmpfs files.");
        } else {
            error!("Cannot open always-on DRM timing trace.");
        }
        true
    }

    /// Records the presentations since the last call
    fn drain_trace(&self, state: &mut Presentation) {
        let crtc = self.crtc_id;
        while let Some(after) = state.traced_sequence {
            let mut request = uapi::PresentTrace {
                abi_version: uapi::ABI_VERSION,
                crtc_id: crtc,
                after_sequence: after,
                newest_sequence: 0,
                count: 0,
                flags: 0,
                events: [uapi::TraceEvent::default(); 64],
                reserved: [0; 4],
            };
            let result = match Raised::raise(Capability::SysAdmin) {
                Ok(_admin) => request.send(self.card.file.as_fd()),
                Err(RaiseError::Unavailable) => Err(io::Error::from_raw_os_error(libc::EACCES)),
                Err(RaiseError::Failed) => Err(io::Error::from_raw_os_error(libc::EPERM)),
            };
            if let Err(e) = result {
                let errno = e.raw_os_error().unwrap_or(0);
                timing_trace::write(format_args!(
                    "kind=trace_error crtc={crtc} after_seq={after} errno={errno}"
                ));
                state.traced_sequence = None;
                return;
            }
            let events = request
                .events
                .get(..request.count as usize)
                .unwrap_or_default();
            let mut previous = after;
            let is_valid = request.abi_version == uapi::ABI_VERSION
                && request.crtc_id == crtc
                && request.after_sequence == after
                && request.count as usize == events.len()
                && request.flags & !uapi::TRACE_OVERFLOW == 0
                && request.reserved == [0; 4]
                && events.iter().all(|event| {
                    let is_newer = event.sequence > previous;
                    previous = event.sequence;
                    is_newer && event.sequence <= request.newest_sequence && event.timestamp_ns != 0
                });
            if !is_valid {
                timing_trace::write(format_args!(
                    "kind=trace_error crtc={crtc} after_seq={after} error=invalid_response"
                ));
                state.traced_sequence = None;
                return;
            }
            let receipt_ns = get_now_ns();
            if request.flags & uapi::TRACE_OVERFLOW != 0 {
                timing_trace::write(format_args!(
                    "kind=trace_overflow crtc={crtc} after_seq={after} first_seq={} newest_seq={} receipt_ns={receipt_ns}",
                    events.first().map_or(0, |event| event.sequence),
                    request.newest_sequence
                ));
            }
            for event in events {
                timing_trace::write(format_args!(
                    "kind=drm_event crtc={crtc} seq={} raw_ns={} receipt_ns={receipt_ns}",
                    event.sequence, event.timestamp_ns
                ));
            }
            state.traced_sequence = Some(previous);
            if events.is_empty() || previous >= request.newest_sequence {
                return;
            }
        }
    }

    /// None once there are no more events
    pub(super) fn run_presentations(&self, state: &mut State, frames: &Frames) -> Option<Status> {
        let get_latch = || self.latch.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if !get_latch().is_needed {
                let timeout = Some(Duration::from_millis(16));
                if self.wait_for_presentation(&mut state.presentation, timeout) == Wait::Unsupported
                    || self.is_hung()
                {
                    return None;
                }
                let is_needed = get_latch().is_needed;
                if !is_needed && !frames.push(false) {
                    return Some(Status::Ok);
                }
                continue;
            }

            let presentation = &mut state.presentation;
            let decision_ns = get_now_ns();
            let decision_sequence = presentation.sequence;
            let last_delivery = presentation.limiter.last_delivery;
            let stored_credit = presentation.limiter.credit;
            let available_credit = presentation.limiter.get_available_credit(decision_ns);
            let deadline_ns = presentation.limiter.get_next_delivery(decision_ns);
            if deadline_ns > get_now_ns() {
                wait_until(deadline_ns);
                presentation
                    .overshoot_logger
                    .add(Duration::from_nanos(get_now_ns() - deadline_ns));
            }
            // Only now, so that a source that is too fast is coalesced
            if self.wait_for_presentation(presentation, None) == Wait::Unsupported || self.is_hung()
            {
                return None;
            }
            match self.dequeue_frame(presentation) {
                Export::Ready => {}
                Export::Empty => return Some(Status::Reinit),
                Export::Unsupported => return None,
            }
            let sequence = presentation.sequence;
            let timestamp_ns = presentation.last_timestamp;
            let generation = get_latch().generation;

            let status = self.capture(state, frames);
            if !matches!(status, Status::Ok | Status::Timeout) {
                return Some(status);
            }
            let presentation = &mut state.presentation;
            if self.wait_for_presentation(presentation, None) == Wait::Unsupported {
                return if frames.push(false) {
                    None
                } else {
                    Some(Status::Ok)
                };
            }
            if self.is_hung() {
                return None;
            }
            if status == Status::Timeout {
                if !frames.push(false) {
                    return Some(Status::Ok);
                }
                continue;
            }

            // Clients don't schedule frames by their timestamps, so the delivery sets the pace
            let delivery_ns = get_now_ns();
            let get_interval = |last| Duration::from_nanos(delivery_ns.saturating_sub(last));
            if let Some(last) = presentation.last_source_ns.replace(timestamp_ns) {
                presentation
                    .source_logger
                    .add(Duration::from_nanos(timestamp_ns - last));
            }
            if let Some(last) = presentation.last_delivery_ns.replace(delivery_ns) {
                presentation.delivery_logger.add(get_interval(last));
            }
            presentation.latency_logger.add(get_interval(timestamp_ns));

            let limiter = &mut presentation.limiter;
            limiter.mark_delivered(delivery_ns);
            let last_selected = presentation.last_selected_sequence.replace(sequence);
            let interval = limiter.interval;
            timing_trace::write(format_args!(
                "kind=selection crtc={} decision_seq={decision_sequence} selected_seq={sequence} coalesced={} raw_ns={timestamp_ns} decision_ns={decision_ns} target_interval_ns={interval} stored_credit_before_ns={stored_credit} available_credit_before_ns={available_credit} deadline_ns={deadline_ns} delivery_ns={delivery_ns} delivery_lateness_ns={} stored_credit_after_ns={} available_credit_after_ns={} waited={} stall_reset={} latch_generation={generation}",
                self.crtc_id,
                last_selected.map_or(0, |last| sequence.saturating_sub(last + 1)),
                delivery_ns as i64 - deadline_ns as i64,
                limiter.credit,
                limiter.get_available_credit(delivery_ns),
                u8::from(deadline_ns > decision_ns),
                u8::from(last_delivery.is_some_and(|last| delivery_ns - last >= interval * 2)),
            ));
            get_latch().mark_delivered(generation);
            if !frames.push(true) {
                return Some(Status::Ok);
            }
        }
    }
}
