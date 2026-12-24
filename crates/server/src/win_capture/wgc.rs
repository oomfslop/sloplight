//! Windows Graphics Capture, in a helper that runs as the user

use std::sync::Arc;
use std::time::{Duration, Instant};

use log::info;
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::core::PCWSTR;

use super::duplication::{create_texture, draw_image, read_texture};
use super::image::{D3dImage, MemoryImage};
use super::{Backend, Base, Shot, to_instant};
use crate::activity;
use crate::ipc::{self, Session, SharedState};
use crate::present_timing;
use crate::settings;
use crate::vdbackend;
use crate::video::backend::{
    CaptureEnd, Frame, FrameSink, Image, Memory, StreamConfig, VideoFormat,
};

/// "wgcc" sends the last frame again when there is no new one
fn is_constant() -> bool {
    settings::get().video.capture.to_bytes() == b"wgcc"
}

/// How long to wait for a frame that should be there. The compositor can work at a fraction of
/// the display's rate, so one can be late by about a frame of the helper, 6 ms at the usual rates.
fn get_grace(is_constant: bool, frame_rate: i32) -> Duration {
    let grace = Duration::from_millis(6);
    if !is_constant || frame_rate <= 0 {
        return grace;
    }
    // Sending the last frame again must be done before the next one is due
    let interval = Duration::from_secs(1) / frame_rate as u32;
    let rest = interval.saturating_sub(Duration::from_millis(2));
    Duration::from_millis(rest.as_millis() as u64).clamp(Duration::from_millis(1), grace)
}

pub struct Wgc {
    /// They change what the session does, and end before it
    _activity: Option<activity::Monitor>,
    _stamper: present_timing::Refinement,
    session: Session,
    is_constant: bool,
    /// Encoders read the texture of the helper instead of a copy
    is_direct: bool,
    /// To send again
    last: Option<Arc<dyn Image>>,
    /// To read frames from
    staging: Option<ID3D11Texture2D>,
    stalled_since: Option<Instant>,
    last_probe: Option<Instant>,
}

impl Wgc {
    pub fn open(base: &Base, name: &str, config: &StreamConfig) -> Self {
        let is_constant = is_constant();
        // A stream of a desk holds windows back in the copy, and a constant rate sends it again
        let is_direct = base.memory != Memory::System
            && settings::get().video.wgc_direct_encoder_input
            && !is_constant
            && !config.needs_stable_images
            && config.format != VideoFormat::Pyrowave
            && config.desk_client.is_empty();
        info!(
            "WGC encoder input: {}",
            if is_direct {
                "direct from the helper's shared frame"
            } else {
                "host snapshot copy"
            }
        );
        let is_in_memory = base.memory == Memory::System;
        let session = Session::new(
            config,
            name,
            &base.device,
            base.is_hdr(),
            // TrueHDR makes the HDR picture itself
            config.has_rtx_hdr || is_in_memory,
        );
        let shared = session.get_shared_state().clone();
        let device_name = PCWSTR(base.output_description.DeviceName.as_ptr());
        Self {
            _activity: watch_activity(base, name, config, shared),
            _stamper: present_timing::start(device_name),
            session,
            is_constant,
            is_direct,
            last: None,
            staging: None,
            stalled_since: None,
            last_probe: None,
        }
    }

    pub fn get_shared_state(&self) -> Arc<SharedState> {
        self.session.get_shared_state().clone()
    }

    /// The helper tells of secure desktops, but runs with the user's token and can miss one. Then
    /// no frames would come any more.
    fn is_stalled_by_secure_desktop(&mut self) -> bool {
        let now = Instant::now();
        let since = *self.stalled_since.get_or_insert(now);
        if now - since < Duration::from_millis(200)
            || self
                .last_probe
                .is_some_and(|probe| now - probe < Duration::from_millis(250))
        {
            return false;
        }
        self.last_probe = Some(now);
        helper_ipc::desktop::is_secure()
    }

    fn take_direct(&mut self, sink: &mut dyn FrameSink) -> Result<Option<Taken>, CaptureEnd> {
        let mut image = sink.pull().ok_or(CaptureEnd::Stopped)?;
        let Some((id, qpc)) = self.session.claim_frame()? else {
            return Ok(None);
        };
        let target = image.get_mut::<D3dImage>().ok_or(CaptureEnd::Failed)?;
        let (surface, record) = self.session.get_frame().ok_or(CaptureEnd::Failed)?;
        target.surface = Some(surface.clone());
        target.record = Some((record.clone(), id));
        target.is_blank = false;
        Ok(Some((image.share(), qpc)))
    }

    fn take_copy(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
    ) -> Result<Option<Taken>, CaptureEnd> {
        let mut qpc = Ok(None);
        // The image is locked first, so that the helper only waits for the copy
        let image = draw_image(base, sink, base.get_format(), |surface| {
            qpc = self.session.read_frame(|texture| unsafe {
                base.context.CopyResource(&surface.texture, texture);
            });
            if let Ok(Some(_)) = qpc {
                base.hold_desk_frame(&surface.texture);
            }
        })?;
        Ok(qpc?.map(|qpc| (image, qpc)))
    }

    fn take_pixels(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
    ) -> Result<Option<Taken>, CaptureEnd> {
        let size = base.source.get_unrotated_size();
        if self.staging.is_none() {
            self.staging = create_texture(&base.device, size, base.get_format(), true);
        }
        let staging = self.staging.as_ref().ok_or(CaptureEnd::Failed)?;
        let copy = |texture: &ID3D11Texture2D| unsafe {
            base.context.CopyResource(staging, texture);
        };
        let Some(qpc) = self.session.read_frame(copy)? else {
            return Ok(None);
        };
        let mut image = sink.pull().ok_or(CaptureEnd::Stopped)?;
        let pixels = image.get_mut::<MemoryImage>().ok_or(CaptureEnd::Failed)?;
        read_texture(&base.context, staging, size.1, pixels).ok_or(CaptureEnd::Failed)?;
        Ok(Some((image.share(), qpc)))
    }
}

/// An image with the time it was composed at
type Taken = (Arc<dyn Image>, i64);

impl Backend for Wgc {
    fn take(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
        timeout: Duration,
    ) -> Result<Option<Shot>, CaptureEnd> {
        self.session.prepare(sink.has_cursor())?;
        let timeout = if timeout.is_zero() {
            get_grace(self.is_constant, base.config.framerate)
        } else {
            timeout
        };
        if !self.session.wait_for_frame(timeout)? {
            if self.is_stalled_by_secure_desktop() {
                info!(
                    "WGC frames stalled while the secure desktop is active; falling back to DXGI capture"
                );
                ipc::note_desktop_switch();
                return Err(CaptureEnd::Reinit);
            }
            let now = Some(Instant::now());
            return Ok(self
                .last
                .as_ref()
                .filter(|_| self.is_constant)
                .map(|image| Shot {
                    frame: Frame {
                        image: image.clone(),
                        captured_at: now,
                        processed_at: now,
                        is_placeholder: false,
                    },
                    paced_at: now,
                }));
        }
        self.stalled_since = None;
        self.last_probe = None;

        // Doesn't change while the session runs, so it needs no lock
        let (surface, _) = self.session.get_frame().ok_or(CaptureEnd::Reinit)?;
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { surface.texture.GetDesc(&mut description) };
        base.check_texture(&description, base.source.get_unrotated_size())?;

        let taken = if self.is_direct {
            self.take_direct(sink)?
        } else if base.memory == Memory::System {
            self.take_pixels(base, sink)?
        } else {
            self.take_copy(base, sink)?
        };
        let Some((image, qpc)) = taken else {
            return Ok(None);
        };
        if self.is_constant {
            self.last = Some(image.clone());
        }
        let now = Some(Instant::now());
        Ok(Some(Shot {
            frame: Frame {
                image,
                captured_at: to_instant(qpc),
                processed_at: now,
                is_placeholder: false,
            },
            // The compositor's times jitter
            paced_at: now,
        }))
    }
}

/// Lets a virtual display's compositor work at a higher rate while a game is on it
fn watch_activity(
    base: &Base,
    name: &str,
    config: &StreamConfig,
    session: Arc<SharedState>,
) -> Option<activity::Monitor> {
    let settings = settings::get();
    let driver = vdbackend::Driver::of(settings.video.dd.use_sunshine_virtual_display_driver);
    // Manual
    if settings.video.dd.refresh_rate_option == 2
        || !settings.frame_limiter.is_game_aware_refresh_enabled()
        || config.framerate <= 0
        || vdbackend::classify_output(driver, name) != Some(true)
    {
        return None;
    }
    let rate = config.framerate as u32;
    Some(activity::Monitor::start(
        name.to_owned(),
        base.output_description.DesktopCoordinates,
        rate.saturating_mul(2),
        rate.saturating_mul(4),
        move |fps| session.set_admission_fps(fps.min(i32::MAX as u32) as i32),
    ))
}
