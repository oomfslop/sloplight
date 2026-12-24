//! A DRM card, whose framebuffers take CAP_SYS_ADMIN to read

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::Path;

use drm::node::{DrmNode, NodeType};
use drm_ffi::{
    DRM_CLIENT_CAP_ATOMIC, DRM_CLIENT_CAP_UNIVERSAL_PLANES, DRM_CLOEXEC, DRM_MODE_FB_MODIFIERS,
    DRM_MODE_OBJECT_CONNECTOR, DRM_MODE_OBJECT_CRTC, DRM_MODE_OBJECT_PLANE, DRM_PLANE_TYPE_CURSOR,
    drm_mode_crtc, drm_mode_fb_cmd, drm_mode_get_plane, gem, mode,
};
use log::{debug, error, info, warn};

use super::super::capability::{Capability, RaiseError, Raised};
use super::helper::Helper;

pub(super) const FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub(super) const MODIFIER_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The names compositors use too
const CONNECTOR_TYPES: [&str; 21] = [
    "Unknown",
    "VGA",
    "DVI-I",
    "DVI-D",
    "DVI-A",
    "Composite",
    "SVIDEO",
    "LVDS",
    "Component",
    "DIN",
    "DP",
    "HDMI-A",
    "HDMI-B",
    "TV",
    "eDP",
    "Virtual",
    "DSI",
    "DPI",
    "Writeback",
    "SPI",
    "USB",
];

pub(super) fn parse_connector_type(name: &str) -> u32 {
    let known = match name {
        "DVII" => "DVI-I",
        "DVID" => "DVI-D",
        "DVIA" => "DVI-A",
        "S-Video" => "SVIDEO",
        "9PinDIN" => "DIN",
        "DisplayPort" => "DP",
        "HDMIA" | "HDMI" => "HDMI-A",
        "HDMIB" => "HDMI-B",
        "VIRTUAL" => "Virtual",
        "WRITEBACK" => "Writeback",
        name => name,
    };
    if let Some(kind) = CONNECTOR_TYPES
        .iter()
        .skip(1)
        .position(|name| *name == known)
    {
        return kind as u32 + 1;
    }
    // Some compositors append the raw type
    if let Some(Ok(kind)) = name.strip_prefix("Unknown").map(str::parse) {
        return kind;
    }
    error!(
        "Unknown Monitor connector type [{name}]: Please report this to the GitHub issue tracker"
    );
    0
}

pub(super) struct Connector {
    pub(super) id: u32,
    pub(super) kind: u32,
    pub(super) index: u32,
    /// Like HDMI-A-1
    pub(super) name: String,
    /// 0 for none
    pub(super) crtc_id: u32,
    pub(super) is_connected: bool,
}

/// The properties of an object; no name for those that couldn't be read
pub(super) struct Properties(Vec<(Option<String>, u64)>);

impl Properties {
    pub(super) fn get(&self, name: &str) -> Option<u64> {
        self.0
            .iter()
            .find(|(key, _)| key.as_deref() == Some(name))
            .map(|(_, value)| *value)
    }

    pub(super) fn is_complete(&self) -> bool {
        self.0.iter().all(|(name, _)| name.is_some())
    }
}

/// A framebuffer with handles to its buffers
pub(super) struct Framebuffer<'a> {
    card: &'a File,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fourcc: u32,
    pub(super) modifier: u64,
    pub(super) handles: [u32; 4],
    pub(super) pitches: [u32; 4],
    pub(super) offsets: [u32; 4],
}

impl Drop for Framebuffer<'_> {
    fn drop(&mut self) {
        // Planes can share a handle, and handles aren't reference counted
        for plane in 0..self.handles.len() {
            let handle = self.handles[plane];
            if handle != 0 && !self.handles[..plane].contains(&handle) {
                let _ = gem::close(self.card.as_fd(), handle);
            }
        }
    }
}

pub(super) struct Card {
    pub(super) file: File,
    pub(super) helper: Option<Helper>,
    pub(super) driver: String,
    planes: Vec<u32>,
}

impl Card {
    pub(super) fn open(path: &Path, avoids_non_atomic: bool) -> Option<Self> {
        let admin = match Raised::raise(Capability::SysAdmin) {
            Ok(admin) => Some(admin),
            Err(RaiseError::Unavailable) => None,
            Err(RaiseError::Failed) => {
                error!("Cannot safely raise the permitted KMS capability.");
                return None;
            }
        };
        let name = path.display();
        let file = (File::options().read(true).write(true).open(path))
            .inspect_err(|e| error!("Couldn't open: {name}: {e}"))
            .ok()?;
        let fd = file.as_fd();
        let mut driver = Vec::new();
        let version = drm_ffi::get_version(fd, Some(&mut driver), None, None)
            .ok()
            .filter(|_| (1..=128).contains(&driver.len()) && !driver.contains(&0));
        let Some(version) = version else {
            error!("Couldn't obtain a valid DRM driver identity for: {name}");
            return None;
        };
        let driver: Vec<u8> = driver.into_iter().map(|byte| byte as u8).collect();
        let driver = String::from_utf8_lossy(&driver).into_owned();
        // Opening a dormant primary node makes this process its master, which would keep the
        // compositor from reclaiming the GPU on resume
        let is_master = drm_ffi::auth::auth_magic_token(fd, 0)
            .map_or_else(|e| e.raw_os_error() != Some(libc::EACCES), |_| true);
        if is_master && drm_ffi::auth::release_master(fd).is_err() {
            error!("Cannot release capture modesetting ownership on {name}");
            return None;
        }
        let helper = if admin.is_none() {
            // Without the capability only the managed virtual display can be captured
            if driver != "vibeshine_drm" {
                return None;
            }
            let helper = Helper::open(fd)
                .inspect_err(|e| error!("The private display capture helper is unavailable: {e}"))
                .ok()?;
            Some(helper)
        } else {
            None
        };
        info!(
            "{name} -> {driver} {}.{}.{}",
            version.version_major, version.version_minor, version.version_patchlevel
        );
        if drm_ffi::set_capability(fd, DRM_CLIENT_CAP_UNIVERSAL_PLANES.into(), true).is_err() {
            error!("GPU driver doesn't support universal planes: {name}");
            return None;
        }
        if drm_ffi::set_capability(fd, DRM_CLIENT_CAP_ATOMIC.into(), true).is_err() {
            warn!("GPU driver doesn't support atomic mode-setting: {name}");
            if avoids_non_atomic {
                info!("Avoiding KMS capture under X11 due to lack of atomic mode-setting");
                return None;
            }
            warn!("Cursor capture may fail without atomic mode-setting support!");
        }
        let mut planes = Vec::new();
        if let Err(e) = mode::get_plane_resources(fd, Some(&mut planes)) {
            error!("Couldn't get drm plane resources: {e}");
            return None;
        }
        Some(Self {
            file,
            helper,
            driver,
            planes,
        })
    }

    pub(super) fn is_nvidia(&self) -> bool {
        self.driver.starts_with("nvidia-drm")
    }

    /// A display without a renderer, which passes the buffers of another GPU on
    pub(super) fn is_virtual(&self) -> bool {
        self.driver == "vibeshine_drm"
    }

    pub(super) fn get_plane(&self, id: u32) -> io::Result<drm_mode_get_plane> {
        mode::get_plane(self.file.as_fd(), id, None)
    }

    pub(super) fn get_planes(&self) -> impl Iterator<Item = drm_mode_get_plane> {
        self.planes.iter().filter_map(|&id| {
            self.get_plane(id)
                .inspect_err(|e| error!("Couldn't get drm plane [{id}]: {e}"))
                .ok()
        })
    }

    /// The planes that show something, without the cursors
    pub(super) fn get_shown_planes(&self) -> impl Iterator<Item = drm_mode_get_plane> {
        self.get_planes()
            .filter(|plane| plane.fb_id != 0 && !self.is_cursor(plane.plane_id))
    }

    pub(super) fn is_cursor(&self, plane_id: u32) -> bool {
        self.get_plane_properties(plane_id).get("type") == Some(DRM_PLANE_TYPE_CURSOR.into())
    }

    pub(super) fn get_crtc(&self, id: u32) -> io::Result<drm_mode_crtc> {
        mode::get_crtc(self.file.as_fd(), id)
    }

    pub(super) fn get_crtc_index(&self, crtc_id: u32) -> Option<usize> {
        let mut crtcs = Vec::new();
        mode::get_resources(self.file.as_fd(), None, Some(&mut crtcs), None, None).ok()?;
        crtcs.iter().position(|&id| id == crtc_id)
    }

    /// Without a probe, which could wake a sleeping GPU
    pub(super) fn get_connector(&self, id: u32) -> io::Result<Connector> {
        let fd = self.file.as_fd();
        let connector = mode::get_connector(fd, id, None, None, None, None, false)?;
        let crtc_id = match connector.encoder_id {
            0 => 0,
            encoder => mode::get_encoder(fd, encoder).map_or(0, |encoder| encoder.crtc_id),
        };
        let kind = CONNECTOR_TYPES
            .get(connector.connector_type as usize)
            .unwrap_or(&"Unknown");
        Ok(Connector {
            id,
            kind: connector.connector_type,
            index: connector.connector_type_id,
            name: format!("{kind}-{}", connector.connector_type_id),
            crtc_id,
            is_connected: connector.connection == 1,
        })
    }

    pub(super) fn get_connectors(&self) -> Vec<Connector> {
        let mut ids = Vec::new();
        let result = mode::get_resources(self.file.as_fd(), None, None, Some(&mut ids), None);
        if let Err(e) = result {
            error!("Couldn't get connector resources: {e}");
            return Vec::new();
        }
        ids.into_iter()
            .filter_map(|id| {
                self.get_connector(id)
                    .inspect_err(|e| error!("Couldn't get drm connector [{id}]: {e}"))
                    .ok()
            })
            .collect()
    }

    fn get_properties(&self, id: u32, kind: u32) -> Properties {
        let fd = self.file.as_fd();
        let (mut ids, mut values) = (Vec::new(), Vec::new());
        if mode::get_properties(fd, id, kind, Some(&mut ids), Some(&mut values)).is_err() {
            return Properties(Vec::new());
        }
        let names = ids.into_iter().map(|id| {
            let property =
                mode::get_property(fd, id, Some(&mut Vec::new()), Some(&mut Vec::new())).ok()?;
            let name = property.name.map(|character| character as u8);
            let length = name
                .iter()
                .position(|&character| character == 0)
                .unwrap_or(name.len());
            Some(String::from_utf8_lossy(&name[..length]).into_owned())
        });
        Properties(names.zip(values).collect())
    }

    pub(super) fn get_plane_properties(&self, id: u32) -> Properties {
        self.get_properties(id, DRM_MODE_OBJECT_PLANE)
    }

    pub(super) fn get_crtc_properties(&self, id: u32) -> Properties {
        self.get_properties(id, DRM_MODE_OBJECT_CRTC)
    }

    pub(super) fn get_connector_properties(&self, id: u32) -> Properties {
        self.get_properties(id, DRM_MODE_OBJECT_CONNECTOR)
    }

    pub(super) fn get_framebuffer(
        &self,
        plane: &drm_mode_get_plane,
    ) -> io::Result<Framebuffer<'_>> {
        let fd = self.file.as_fd();
        if let Some(helper) = &self.helper {
            let exported = helper.get_framebuffer(plane.plane_id, plane.crtc_id, plane.fb_id)?;
            let frame = &exported.frame;
            let mut framebuffer = Framebuffer {
                card: &self.file,
                width: frame.width,
                height: frame.height,
                fourcc: frame.fourcc,
                modifier: frame.modifier,
                handles: [0; 4],
                pitches: frame.pitches,
                offsets: frame.offsets,
            };
            // Handles are local to an open file, so the helper passes descriptors
            for (handle, buffer) in framebuffer.handles.iter_mut().zip(&exported.dma_bufs) {
                if let Some(buffer) = buffer {
                    *handle = gem::fd_to_handle(fd, buffer.as_fd())?.handle;
                }
            }
            return Ok(framebuffer);
        }

        let admin = Raised::raise(Capability::SysAdmin).map_err(|e| {
            error!("Cannot inspect a KMS framebuffer because {e}");
            io::Error::from(io::ErrorKind::PermissionDenied)
        })?;
        let framebuffer = mode::get_framebuffer2(fd, plane.fb_id);
        let legacy = framebuffer
            .is_err()
            .then(|| mode::get_framebuffer(fd, plane.fb_id));
        drop(admin);
        if let Ok(framebuffer) = framebuffer {
            let has_modifier = framebuffer.flags & DRM_MODE_FB_MODIFIERS != 0;
            return Ok(Framebuffer {
                card: &self.file,
                width: framebuffer.width,
                height: framebuffer.height,
                fourcc: framebuffer.pixel_format,
                modifier: if has_modifier {
                    framebuffer.modifier[0]
                } else {
                    MODIFIER_INVALID
                },
                handles: framebuffer.handles,
                pitches: framebuffer.pitches,
                offsets: framebuffer.offsets,
            });
        }
        let drm_mode_fb_cmd {
            width,
            height,
            handle,
            pitch,
            ..
        } = legacy.unwrap_or(Err(io::ErrorKind::NotFound.into()))?;
        Ok(Framebuffer {
            card: &self.file,
            width,
            height,
            fourcc: FORMAT_XRGB8888,
            modifier: MODIFIER_INVALID,
            handles: [handle, 0, 0, 0],
            pitches: [pitch, 0, 0, 0],
            offsets: [0; 4],
        })
    }

    /// The DMA-BUF of a handle, for an imported buffer the one of its producer
    pub(super) fn export(&self, handle: u32) -> io::Result<OwnedFd> {
        let exported = gem::handle_to_fd(self.file.as_fd(), handle, DRM_CLOEXEC)?;
        Ok(unsafe { OwnedFd::from_raw_fd(exported.fd) })
    }

    /// Opens the GPU that encodes, and finds its path
    pub(super) fn open_renderer(
        &self,
        path: &Path,
        selected: &str,
    ) -> io::Result<(OwnedFd, String)> {
        let path = path.to_string_lossy().into_owned();
        let renderer = if self.is_virtual() {
            Some(selected.to_owned())
        } else {
            DrmNode::from_file(&self.file)
                .ok()
                .and_then(|node| node.dev_path_with_type(NodeType::Render))
                .map(|path| path.to_string_lossy().into_owned())
        };
        let Some(renderer) = renderer else {
            warn!("No render device name for: {path}");
            return Ok((self.file.try_clone()?.into(), path));
        };
        debug!("Opening render node: {renderer}");
        let file = match File::options().read(true).write(true).open(&renderer) {
            Ok(file) => file,
            Err(e) if self.is_virtual() => {
                error!("Cannot encode the private display using render node {renderer}: {e}");
                return Err(e);
            }
            Err(e) => {
                warn!("Couldn't open render node: {renderer}: {e}");
                self.file.try_clone()?
            }
        };
        let is_renderer =
            || DrmNode::from_file(&file).is_ok_and(|node| node.ty() == NodeType::Render);
        if self.is_virtual() && !is_renderer() {
            error!("The private display requires a physical GPU render node; selected {renderer}");
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok((file.into(), renderer))
    }
}
