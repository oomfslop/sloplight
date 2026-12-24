//! Frames our virtual display driver pushes

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT,
    DXGI_FORMAT_B8G8R8A8_UNORM,
};

use super::duplication::draw_image;
use super::{Backend, Base, Shot, to_instant};
use crate::frame_push::Session;
use crate::sunshine_vd;
use crate::video::backend::{CaptureEnd, Frame, FrameSink};

pub struct Pushed {
    /// None once it ended
    session: Option<Session>,
    is_stopped: Arc<AtomicBool>,
    last_frame_at: Instant,
}

impl Pushed {
    pub fn open(base: &Base, name: &str) -> Option<Self> {
        let session = start_session(base, name)
            .inspect_err(|reason| {
                debug!("Frame-push initialization rejected: {reason}; using WGC fallback.");
            })
            .ok()?;
        base.format
            .store(DXGI_FORMAT_B8G8R8A8_UNORM.0, Ordering::Release);
        Some(Self {
            session: Some(session),
            is_stopped: Arc::default(),
            last_frame_at: Instant::now(),
        })
    }

    pub fn get_stop_flag(&self) -> Arc<AtomicBool> {
        self.is_stopped.clone()
    }
}

fn start_session(base: &Base, name: &str) -> Result<Session, String> {
    let (target, owner, path) = sunshine_vd::get_frame_push_target(name)
        .filter(|(target, _, path)| {
            target.lease_id != 0
                && target.display_id != 0
                && target.display_generation != 0
                && path.first().is_some_and(|&c| c != 0)
        })
        .ok_or("no owner-authenticated live target was returned")?;
    if (target.width, target.height) != base.source.get_unrotated_size()
        || target.adapter_luid != base.source.adapter_description.AdapterLuid
    {
        return Err("the target doesn't match the selected output".to_owned());
    }
    // The driver can push scRGB, but doesn't tell enough to map its colors
    let space = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    if DXGI_FORMAT(target.format as i32) != DXGI_FORMAT_B8G8R8A8_UNORM
        || DXGI_COLOR_SPACE_TYPE(target.color_space as i32) != space
        || base.color.is_none_or(|color| color.ColorSpace != space)
    {
        return Err("only SDR is supported".to_owned());
    }
    let session = Session::start(&base.device, &base.context, &target, owner, &path)?;
    info!(
        "Frame-push capture adapter bound to display {} generation {} on {}x{}.",
        target.display_id, target.display_generation, target.width, target.height
    );
    Ok(session)
}

impl Backend for Pushed {
    fn take(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
        timeout: Duration,
    ) -> Result<Option<Shot>, CaptureEnd> {
        if self.is_stopped.load(Ordering::Acquire) {
            return Err(CaptureEnd::Stopped);
        }
        let session = self.session.as_mut().ok_or(CaptureEnd::Reinit)?;
        let Some(qpc) = session
            .next(timeout.as_millis() as u32)
            .map_err(|()| CaptureEnd::Reinit)?
        else {
            if self.last_frame_at.elapsed() >= Duration::from_secs(2) {
                warn!(
                    "Frame-push producer stopped publishing; restarting capture through the selector."
                );
                self.session = None;
                return Err(CaptureEnd::Reinit);
            }
            return Ok(None);
        };
        self.last_frame_at = Instant::now();
        let texture = session.get_texture().ok_or(CaptureEnd::Reinit)?;
        let image = draw_image(base, sink, base.get_format(), |surface| unsafe {
            base.context.CopyResource(&surface.texture, texture);
            base.context.Flush();
        })?;
        if unsafe { base.device.GetDeviceRemovedReason() }.is_err() {
            return Err(CaptureEnd::Reinit);
        }
        let now = Some(Instant::now());
        Ok(Some(Shot {
            frame: Frame {
                image,
                captured_at: to_instant(qpc as i64),
                processed_at: now,
                is_placeholder: false,
            },
            paced_at: now,
        }))
    }

    fn close(&mut self) {
        self.session = None;
    }
}
