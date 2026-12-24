//! Capture of the framebuffers that DRM cards scan out

use std::ffi::CString;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use drm_ffi::{DRM_MODE_ROTATE_90, DRM_MODE_ROTATE_180, DRM_MODE_ROTATE_270, drm_mode_get_plane};
use log::{debug, error, info, warn};

use self::card::Card;
use self::cursor::CursorPlane;
use self::outputs::{
    Output, find_named_output, find_outputs, get_card_name, get_crtc_size, log_plane, open_cards,
    parse_index,
};
use self::pacing::Latch;
use self::presentation::Presentation;
use super::{
    Capture, Config, Display, Frames, GammaLut, Geometry, HdrMetadata, Info, Status, Surface,
    SurfaceFrame, get_now_ns, run_at_rate,
};
use crate::linux_display::is_hyprland_kms_session;

mod card;
mod cursor;
mod hdr;
mod helper;
mod outputs;
mod pacing;
mod presentation;
mod uapi;

struct Kms {
    card: Card,
    plane_id: u32,
    crtc_id: u32,
    connector_id: Option<u32>,
    /// What the encoder starts with
    hdr_blob_id: Option<u64>,
    hdr: hdr::Generation,
    /// The whole framebuffer, which the output may be a part of
    image_size: (u32, u32),
    image_offset: (i32, i32),
    interval: Duration,
    trace: super::Trace,
    is_event_driven: AtomicBool,
    latch: Mutex<Latch>,
    state: Mutex<State>,
}

/// Of the capture thread
struct State {
    cursor: CursorPlane,
    gamma: GammaLut,
    presentation: Presentation,
}

impl Kms {
    /// Whether the output is known to be SDR, which only one backend requires
    fn is_sdr_allowed(&self, initializes: bool) -> bool {
        if !is_hyprland_kms_session() {
            return true;
        }
        let Some(id) = self.connector_id else {
            return false;
        };
        let is_connected = (self.card.get_connector(id))
            .is_ok_and(|connector| connector.is_connected && connector.crtc_id == self.crtc_id);
        if !is_connected {
            return false;
        }
        let properties = self.card.get_connector_properties(id);
        if !properties.is_complete() {
            return false;
        }
        let blob_id = properties.get("HDR_OUTPUT_METADATA");
        match hdr::State::read(&self.card.file, blob_id) {
            Some(state) if state.is_sdr() => !initializes || self.hdr.initialize_sdr(state),
            _ => false,
        }
    }

    fn check_hdr(&self) -> bool {
        // Metadata can change without another blob id
        if !self.is_sdr_allowed(false) {
            error!("Hyprland KMS capture requires verified SDR connector state");
            return false;
        }
        let Some(id) = self.connector_id else {
            return true;
        };
        let requires_sdr = is_hyprland_kms_session();
        let properties = self.card.get_connector_properties(id);
        let blob_id = properties.get("HDR_OUTPUT_METADATA");
        // This read can fail even if the one before didn't
        if requires_sdr && (blob_id.is_none() || !properties.is_complete()) {
            error!("Hyprland KMS connector properties became unreadable");
            return false;
        }
        if !self
            .hdr
            .refresh(&self.card.file, self.hdr_blob_id, blob_id, requires_sdr)
        {
            info!("Reinitializing capture after HDR metadata change");
            return false;
        }
        true
    }

    fn get_surface(&self, plane: &drm_mode_get_plane) -> Result<Surface, Status> {
        let framebuffer = self.card.get_framebuffer(plane).map_err(|e| {
            // Happens while the display is reconfigured
            warn!("Couldn't get drm fb for plane [{}]: {e}", plane.fb_id);
            Status::Timeout
        })?;
        if framebuffer.handles[0] == 0 {
            error!(
                "Couldn't get handle for DRM Framebuffer [{}]: Probably not permitted",
                plane.fb_id
            );
            return Err(Status::Error);
        }
        let mut surface = Surface {
            width: framebuffer.width,
            height: framebuffer.height,
            fourcc: framebuffer.fourcc,
            modifier: framebuffer.modifier,
            requires_direct_import: self.card.is_virtual(),
            ..Surface::default()
        };
        for (id, plane) in surface.planes.iter_mut().enumerate() {
            if framebuffer.handles[id] == 0 {
                continue;
            }
            let fd = self.card.export(framebuffer.handles[id]).map_err(|e| {
                error!("Couldn't get primary file descriptor for Framebuffer: {e}");
                Status::Error
            })?;
            plane.fd = Some(fd);
            plane.pitch = framebuffer.pitches[id];
            plane.offset = framebuffer.offsets[id];
        }
        Ok(surface)
    }

    fn refresh(&self, state: &mut State) -> Result<(Surface, u64), Status> {
        if !self.check_hdr() {
            return Err(Status::Reinit);
        }
        let (surface, timestamp_ns) = match state.presentation.pending_frame.take() {
            Some(frame) => frame,
            None => {
                let timestamp_ns = get_now_ns();
                // A disconnected output has no framebuffer
                let plane = (self.card.get_plane(self.plane_id).ok())
                    .filter(|plane| plane.fb_id != 0)
                    .ok_or(Status::Reinit)?;
                (self.get_surface(&plane)?, timestamp_ns)
            }
        };
        if (surface.width, surface.height) != self.image_size {
            return Err(Status::Reinit);
        }
        state.cursor.update(&self.card);
        Ok((surface, timestamp_ns))
    }

    fn update_gamma(&self, gamma: &mut GammaLut) {
        let properties = self.card.get_crtc_properties(self.crtc_id);
        let blob_id = properties.get("GAMMA_LUT").unwrap_or(0);
        if blob_id == gamma.serial {
            return;
        }
        *gamma = GammaLut {
            serial: blob_id,
            entries: Vec::new(),
        };
        if blob_id == 0 {
            return;
        }
        let mut blob = Vec::new();
        let fd = std::os::fd::AsFd::as_fd(&self.card.file);
        let result = drm_ffi::mode::get_property_blob(fd, blob_id as u32, Some(&mut blob));
        // struct drm_color_lut: red, green, blue, and padding
        let (entries, rest) = blob.as_chunks::<8>();
        if result.is_err() || entries.len() < 2 || !rest.is_empty() {
            warn!("Ignoring invalid CRTC GAMMA_LUT blob [{blob_id}]");
            return;
        }
        gamma.entries = entries
            .iter()
            .map(|entry| {
                [0, 2, 4].map(|offset| u16::from_ne_bytes([entry[offset], entry[offset + 1]]))
            })
            .collect();
        info!(
            "Applying {}-entry CRTC GAMMA_LUT during KMS capture.",
            entries.len()
        );
    }

    fn capture(&self, state: &mut State, frames: &Frames) -> Status {
        let host_processing_ns = get_now_ns();
        if !frames.pull() {
            return Status::Interrupted;
        }
        let (surface, timestamp_ns) = match self.refresh(state) {
            Ok(frame) => frame,
            Err(status) => return status,
        };
        if frames.keeps_surfaces() {
            self.update_gamma(&mut state.gamma);
        }
        frames.fill_surface(SurfaceFrame {
            surface,
            timestamp_ns,
            host_processing_ns,
            cursor: state.cursor.get_visible().filter(|_| frames.has_cursor()),
            image_offset: self.image_offset,
            gamma: Some(&state.gamma),
        })
    }
}

impl Capture for Kms {
    fn run(&self, frames: &Frames) -> Status {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_event_driven() {
            return self.run_presentations(&mut state, frames).unwrap_or_else(|| {
                error!(
                    "Vibeshine DRM presentation events became unavailable; refusing fixed-rate KMS fallback."
                );
                self.is_event_driven.store(false, Ordering::Relaxed);
                Status::Error
            });
        }
        if self.card.is_virtual() {
            return Status::Error;
        }
        run_at_rate(self.interval, frames, || self.capture(&mut state, frames))
    }

    fn is_event_driven(&self) -> bool {
        self.is_event_driven.load(Ordering::Relaxed)
    }

    fn request_refresh(&self) {
        if self.is_event_driven() {
            self.latch
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .request();
        }
    }

    fn commit_pending_metadata(&self) -> bool {
        if !self.hdr.commit_pending() {
            return false;
        }
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .presentation
            .reset(self.interval);
        self.request_refresh();
        true
    }

    fn is_hdr(&self) -> bool {
        let state = self.hdr.get_selected(&self.card.file, self.hdr_blob_id);
        match state {
            None if self.hdr_blob_id.unwrap_or(0) != 0 => {
                warn!("HDR metadata unavailable; selecting SDR for this capture generation");
            }
            Some(state) if !state.is_sdr() && !state.is_hdr() => {
                warn!("Unsupported HDR EOTF: {}", state.eotf);
            }
            _ => {}
        }
        state.is_some_and(|state| state.is_hdr())
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        self.hdr
            .get_selected(&self.card.file, self.hdr_blob_id)
            .filter(hdr::State::is_hdr)
            .map(|state| state.metadata)
    }
}

pub(super) fn get_names(config: &Config) -> Vec<String> {
    let mut outputs = find_outputs(config);
    // Old configurations have the index, which gets the first place instead of a name
    let index = parse_index(&config.kms.active_output);
    if let Some(id) = outputs
        .iter()
        .position(|output| Some(output.index) == index)
    {
        outputs[..=id].rotate_right(1);
    }
    outputs.into_iter().map(|output| output.name).collect()
}

fn find_cursor_plane(card: &Card, crtc_id: u32) -> Option<u32> {
    let mask = 1u32.checked_shl(card.get_crtc_index(crtc_id)? as u32)?;
    // Hidden cursors look like unused planes
    let plane = card
        .get_planes()
        .find(|plane| plane.possible_crtcs & mask != 0 && card.is_cursor(plane.plane_id))?;
    if plane.possible_crtcs != mask {
        warn!("Cursor plane spans multiple CRTCs!");
    }
    info!("Found cursor plane [{}]", plane.plane_id);
    Some(plane.plane_id)
}

/// Continues if the plane can't be captured, but another could
fn open_plane(
    card: Card,
    path: &std::path::Path,
    plane: &drm_mode_get_plane,
    outputs: &[Output],
    selected: Option<&Output>,
    config: &Config,
) -> ControlFlow<Option<Display>, Card> {
    let framebuffer = match card.get_framebuffer(plane) {
        Ok(framebuffer) if framebuffer.handles[0] != 0 => framebuffer,
        Ok(_) => {
            error!(
                "Couldn't get handle for DRM Framebuffer [{}]: Probably not permitted",
                plane.fb_id
            );
            return ControlFlow::Break(None);
        }
        Err(e) => {
            error!("Couldn't get drm fb for plane [{}]: {e}", plane.fb_id);
            return ControlFlow::Break(None);
        }
    };
    if let Err(e) = card.export(framebuffer.handles[0]) {
        error!(
            "Couldn't get primary file descriptor for Framebuffer [{}]: {e}",
            plane.fb_id
        );
    }
    let crtc = match card.get_crtc(plane.crtc_id) {
        Ok(crtc) => crtc,
        Err(e) => {
            error!("Couldn't get CRTC info: {e}");
            drop(framebuffer);
            return ControlFlow::Continue(card);
        }
    };
    let Ok((renderer, renderer_path)) = card.open_renderer(path, &config.render_device) else {
        return ControlFlow::Break(None);
    };
    info!("Found monitor for DRM screencasting");
    log_plane(&card, plane, &framebuffer, &crtc);

    let get_max = |get: fn(&Output) -> i32| outputs.iter().map(get).max().unwrap_or(0).max(0);
    let mut geometry = Geometry {
        env_width: get_max(|output| output.viewport.x + output.viewport.width),
        env_height: get_max(|output| output.viewport.y + output.viewport.height),
        env_logical_width: get_max(|output| output.viewport.x + output.viewport.logical_width),
        env_logical_height: get_max(|output| output.viewport.y + output.viewport.logical_height),
        ..Geometry::default()
    };
    let card_name = get_card_name(path);
    let output = outputs
        .iter()
        .find(|output| output.card == card_name && output.crtc_id == plane.crtc_id);
    let mut output_name = String::new();
    if let Some(Output { viewport, .. }) = output {
        output_name = viewport.name.clone();
        (geometry.width, geometry.height) = (viewport.width, viewport.height);
        geometry.logical_width = viewport.logical_width;
        geometry.logical_height = viewport.logical_height;
        (geometry.offset_x, geometry.offset_y) = (viewport.x, viewport.y);
        match card
            .get_plane_properties(plane.plane_id)
            .get("rotation")
            .map(|value| value as u32)
        {
            None => {
                error!("Failed to determine panel orientation, defaulting to landscape.");
            }
            Some(DRM_MODE_ROTATE_270) => {
                debug!("Detected panel orientation at 90, swapping width and height.");
                (geometry.width, geometry.height) = (viewport.height, viewport.width);
            }
            Some(DRM_MODE_ROTATE_90 | DRM_MODE_ROTATE_180) => {
                warn!("Panel orientation is unsupported, screen capture may not work correctly.");
            }
            _ => {}
        }
    } else {
        warn!("Couldn't find crtc_id, this shouldn't have happened :\\");
        (geometry.width, geometry.height) = get_crtc_size(&crtc);
        (geometry.offset_x, geometry.offset_y) = (crtc.x as i32, crtc.y as i32);
    }

    // Mirrored connectors share a CRTC
    let connector_id = (card.get_connectors().into_iter())
        .filter(|connector| connector.crtc_id == plane.crtc_id)
        .filter(|connector| {
            !is_hyprland_kms_session()
                || connector.is_connected
                    && selected.is_some_and(|output| output.connector == connector.name)
        })
        .last()
        .map(|connector| connector.id);
    if let Some(id) = connector_id {
        info!("Found connector ID [{id}]");
    }
    let hdr_blob_id =
        connector_id.and_then(|id| card.get_connector_properties(id).get("HDR_OUTPUT_METADATA"));
    let cursor_plane_id = find_cursor_plane(&card, plane.crtc_id);
    if cursor_plane_id.is_none() {
        warn!("No KMS cursor plane found. Cursor may not be displayed while streaming!");
    }

    let Some(interval) = config.get_interval() else {
        error!("Invalid KMS capture frame interval.");
        return ControlFlow::Break(None);
    };
    let image_size = (framebuffer.width, framebuffer.height);
    let image_offset = (crtc.x as i32, crtc.y as i32);
    drop(framebuffer);
    let kms = Kms {
        card,
        plane_id: plane.plane_id,
        crtc_id: plane.crtc_id,
        connector_id,
        hdr_blob_id,
        hdr: hdr::Generation::default(),
        image_size,
        image_offset,
        interval,
        trace: config.kms.trace,
        is_event_driven: AtomicBool::new(false),
        latch: Mutex::default(),
        state: Mutex::new(State {
            cursor: CursorPlane::new(cursor_plane_id),
            gamma: GammaLut::default(),
            presentation: Presentation::new(interval),
        }),
    };
    if kms.card.is_virtual() && !kms.initialize_presentations() {
        return ControlFlow::Break(None);
    }
    info!(
        "Linux KMS capture dimensions: output={} framebuffer={}x{} viewport={}x{} logical={}x{} stream_request={}x{}.",
        if output_name.is_empty() {
            "unresolved"
        } else {
            &output_name
        },
        image_size.0,
        image_size.1,
        geometry.width,
        geometry.height,
        geometry.logical_width,
        geometry.logical_height,
        config.width,
        config.height
    );
    if !kms.is_sdr_allowed(true) {
        error!("Hyprland KMS capture requires verified SDR connector state");
        return ControlFlow::Break(None);
    }
    ControlFlow::Break(Some(Display {
        info: Info {
            geometry,
            image_offset,
            renderer: Some(renderer),
            renderer_path: CString::new(renderer_path).unwrap_or_default(),
            output_name: CString::new(output_name).unwrap_or_default(),
            ..Info::default()
        },
        source: Box::new(kms),
    }))
}

pub(super) fn open(config: &Config) -> Option<Display> {
    // An encoder probe may ask for a display before anything enumerated them
    let outputs = find_outputs(config);
    let name = &config.display_name;
    let index = if name.is_empty() {
        Some(0)
    } else {
        parse_index(name)
    };
    let selected = match index {
        Some(_) => None,
        None => {
            let output = find_named_output(&outputs, name)?;
            debug!(
                "Resolved DRM connector [{name}] to monitor [{}] on {}",
                output.index, output.card
            );
            Some(output)
        }
    };

    let mut skipped = 0;
    for (path, mut card) in open_cards(config, false) {
        if selected.is_some_and(|output| output.card != get_card_name(&path)) {
            continue;
        }
        let planes: Vec<_> = card.get_shown_planes().collect();
        for plane in planes {
            match selected {
                Some(output) if output.crtc_id != plane.crtc_id => continue,
                None if Some(skipped) != index => {
                    skipped += 1;
                    continue;
                }
                _ => {}
            }
            match open_plane(card, &path, &plane, &outputs, selected, config) {
                ControlFlow::Break(display) => return display,
                ControlFlow::Continue(same) => card = same,
            }
        }
    }
    None
}
