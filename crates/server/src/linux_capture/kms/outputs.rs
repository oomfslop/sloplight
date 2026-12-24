//! The outputs that KMS shows, their names, and where they are on the desktop

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use drm_ffi::{drm_mode_crtc, drm_mode_get_plane, mode};
use log::{debug, error, info, warn};

use super::super::Config;
use super::super::wayland::{Client, Monitor, get_monitors};
use super::card::{Card, Framebuffer, parse_connector_type};

#[derive(Clone, Debug, Default)]
pub(super) struct Viewport {
    pub(super) name: String,
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) logical_width: i32,
    pub(super) logical_height: i32,
}

pub(super) struct Output {
    /// Like card0
    pub(super) card: String,
    pub(super) crtc_id: u32,
    /// Among everything that is shown, which old configurations have as the name
    pub(super) index: u32,
    pub(super) connector: String,
    connector_kind: u32,
    connector_index: u32,
    /// Has the card too if several cards have the connector
    pub(super) name: String,
    pub(super) viewport: Viewport,
}

/// The cards that the encoder can take buffers from, with their paths
pub(super) fn open_cards(config: &Config, warns: bool) -> impl Iterator<Item = (PathBuf, Card)> {
    let kms = &config.kms;
    fs::read_dir("/dev/dri").into_iter().flatten().flatten().filter_map(move |entry| {
        let path = entry.path();
        let name = get_card_name(&path);
        if !name.starts_with("card") {
            return None;
        }
        let card = Card::open(&path, kms.avoids_non_atomic)?;
        // Private displays forward the buffers of the GPU that renders them
        if kms.needs_cuda_import && !card.is_nvidia() && !card.is_virtual() {
            debug!("{name:?} does not support CUDA framebuffer import");
            if !kms.is_nvenc_forced {
                return None;
            }
            if warns {
                warn!("Using NVENC with your display connected to a different GPU may not work properly!");
            }
        }
        // On hybrid laptops NVIDIA may drive the display while Intel renders
        if kms.skips_nvidia && card.is_nvidia() {
            debug!("{name:?} is an NVIDIA card, skipping for VAAPI");
            return None;
        }
        Some((path, card))
    })
}

pub(super) fn get_card_name(path: &Path) -> String {
    path.file_name()
        .map(OsStr::to_string_lossy)
        .unwrap_or_default()
        .into_owned()
}

/// The size of the mode
pub(super) fn get_crtc_size(crtc: &drm_mode_crtc) -> (i32, i32) {
    if crtc.mode_valid == 0 {
        return (0, 0);
    }
    (crtc.mode.hdisplay.into(), crtc.mode.vdisplay.into())
}

pub(super) fn log_plane(
    card: &Card,
    plane: &drm_mode_get_plane,
    framebuffer: &Framebuffer,
    crtc: &drm_mode_crtc,
) {
    let (width, height) = get_crtc_size(crtc);
    debug!("crtc({}, {})", crtc.x, crtc.y);
    debug!("crtc({width}, {height})");
    debug!("plane->possible_crtcs == {}", plane.possible_crtcs);
    debug!("crtc_id({})", plane.crtc_id);
    debug!(
        "Resolution: {}x{}: Pitch: {}: Offset: {}",
        framebuffer.width, framebuffer.height, framebuffer.pitches[0], framebuffer.offsets[0]
    );
    let mut formats = Vec::new();
    let fd = std::os::fd::AsFd::as_fd(&card.file);
    if mode::get_plane(fd, plane.plane_id, Some(&mut formats)).is_ok() {
        let formats: Vec<_> = (formats.iter())
            .map(|format| String::from_utf8_lossy(&format.to_le_bytes()).into_owned())
            .collect();
        debug!("Format [{}]", formats.join(", "));
    }
}

/// Finds where the outputs are on the desktop, which only the compositor knows. Its names aren't
/// standardized, so this is guesswork
fn correlate_to_wayland(outputs: &mut [Output], monitors: &[Monitor]) {
    info!("-------- Start of KMS monitor list --------");
    for monitor in monitors {
        let name = &monitor.name;
        let find = |matches: &dyn Fn(&Output) -> bool| -> Vec<usize> {
            outputs
                .iter()
                .enumerate()
                .filter_map(|(id, output)| matches(output).then_some(id))
                .collect()
        };
        let mut candidates = find(&|output| output.connector.eq_ignore_ascii_case(name));
        if candidates.is_empty() {
            // Some compositors use other names for the type, like HDMI-1
            let (kind, index) = name.rsplit_once('-').map_or((&**name, 1), |(kind, index)| {
                (kind, index.parse().unwrap_or(1).max(1))
            });
            let kind = parse_connector_type(kind);
            candidates =
                find(&|output| output.connector_kind == kind && output.connector_index == index);
        }
        if candidates.len() > 1 {
            candidates.retain(|&id| {
                let viewport = &outputs[id].viewport;
                (viewport.width, viewport.height) == (monitor.width, monitor.height)
            });
        }
        let [id] = candidates[..] else {
            warn!("Couldn't uniquely correlate Wayland output [{name}] to a DRM connector");
            continue;
        };
        let output = &mut outputs[id];
        let viewport = &mut output.viewport;
        viewport.name = name.clone();
        (viewport.x, viewport.y) = (monitor.x, monitor.y);
        viewport.logical_width = monitor.logical_width;
        viewport.logical_height = monitor.logical_height;
        if (viewport.width, viewport.height) != (monitor.width, monitor.height) {
            warn!(
                "Mismatch on expected Resolution compared to actual resolution: {}x{} vs {}x{}",
                viewport.width, viewport.height, monitor.width, monitor.height
            );
        }
        info!(
            "Monitor {} is {name}: {}",
            output.index, monitor.description
        );
    }
    info!("--------- End of KMS monitor list ---------");
}

/// Only decimal digits, unlike the connector names
pub(super) fn parse_index(name: &str) -> Option<u32> {
    name.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| name.parse().ok())?
}

pub(super) fn find_outputs(config: &Config) -> Vec<Output> {
    if !Path::new("/dev/dri").exists() {
        warn!("Couldn't find /dev/dri, kmsgrab won't be enabled");
        return Vec::new();
    }
    let mut outputs = Vec::new();
    let mut count = 0;
    for (path, card) in open_cards(config, true) {
        // Only an active CRTC has a framebuffer
        let mut connectors = BTreeMap::new();
        for connector in card.get_connectors() {
            if connector.crtc_id != 0 {
                connectors.entry(connector.crtc_id).or_insert(connector);
            }
        }
        let mut shown = BTreeMap::new();
        for plane in card.get_shown_planes() {
            let framebuffer = match card.get_framebuffer(&plane) {
                Ok(framebuffer) => framebuffer,
                Err(e) => {
                    error!("Couldn't get drm fb for plane [{}]: {e}", plane.fb_id);
                    continue;
                }
            };
            if framebuffer.handles[0] == 0 {
                error!(
                    "Couldn't get handle for DRM Framebuffer [{}]: Probably not permitted",
                    plane.fb_id
                );
                if config.kms.is_sandboxed {
                    error!(
                        "AppImage and Flatpak do not support KMS capture. Use another capture method."
                    );
                }
                break;
            }
            let crtc = match card.get_crtc(plane.crtc_id) {
                Ok(crtc) => crtc,
                Err(e) => {
                    error!("Couldn't get CRTC info: {e}");
                    continue;
                }
            };
            log_plane(&card, &plane, &framebuffer, &crtc);
            let (width, height) = get_crtc_size(&crtc);
            let viewport = Viewport {
                x: crtc.x as i32,
                y: crtc.y as i32,
                width,
                height,
                ..Viewport::default()
            };
            shown.entry(plane.crtc_id).or_insert((count, viewport));
            count += 1;
        }
        for (crtc_id, (index, viewport)) in shown {
            if let Some(connector) = connectors.remove(&crtc_id) {
                outputs.push(Output {
                    card: get_card_name(&path),
                    crtc_id,
                    index,
                    name: connector.name.clone(),
                    connector: connector.name,
                    connector_kind: connector.kind,
                    connector_index: connector.index,
                    viewport,
                });
            }
        }
    }

    static HAS_COMPOSITOR: OnceLock<bool> = OnceLock::new();
    if *HAS_COMPOSITOR.get_or_init(|| Client::open_session(None).is_some()) {
        correlate_to_wayland(&mut outputs, &get_monitors());
    }
    for Output { viewport, .. } in &outputs {
        debug!("Monitor description");
        debug!("Resolution: {}x{}", viewport.width, viewport.height);
        debug!("Offset: {}x{}", viewport.x, viewport.y);
    }
    outputs.sort_by_key(|output| output.index);
    for id in 0..outputs.len() {
        let connector = &outputs[id].connector;
        if outputs
            .iter()
            .filter(|output| output.connector == *connector)
            .count()
            > 1
        {
            outputs[id].name = format!("{}:{connector}", outputs[id].card);
        }
    }
    outputs
}

/// The exact name, or a connector that only one card has
pub(super) fn find_named_output<'a>(outputs: &'a [Output], name: &str) -> Option<&'a Output> {
    if let Some(output) = outputs
        .iter()
        .find(|output| output.name.eq_ignore_ascii_case(name))
    {
        return Some(output);
    }
    let mut matches = outputs
        .iter()
        .filter(|output| output.connector.eq_ignore_ascii_case(name));
    matches.next().filter(|_| matches.next().is_none())
}
