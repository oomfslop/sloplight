//! Which ways to capture there are, and which one displays are opened with

use std::ffi::c_void;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use parking_lot::Mutex;

use super::display::LinuxDisplay;
use super::{cuda, egl};
use crate::WriteBytes;
use crate::linux_capture::capability::{self, Capability};
use crate::linux_capture::{self, Bound, Config, Source};
use crate::linux_display;
use crate::settings;
use crate::video::backend::{AdapterId, Display, Memory, StreamConfig};

/// Selected at startup
static SOURCES: Mutex<Vec<Source>> = Mutex::new(Vec::new());

fn has_source(source: Source) -> bool {
    SOURCES.lock().contains(&source)
}

pub fn is_gamescope_selected() -> bool {
    has_source(Source::Gamescope)
}

fn uses_nvfbc(memory: Memory) -> bool {
    memory == Memory::Cuda && has_source(Source::Nvfbc)
}

/// Whether PyroWave can encode what is captured
pub fn can_capture_without_cuda() -> bool {
    !has_source(Source::Nvfbc)
}

/// The setting, empty to find one that works
fn get_capture() -> String {
    settings::get().video.capture.to_str()
}

fn list(source: Source, memory: Memory) -> Vec<String> {
    linux_capture::get_names(source, &Config::new(memory), None)
}

/// Whether KMS may be needed for a private display once the capture was selected
fn has_automatic_private_displays() -> bool {
    get_capture().is_empty() && linux_display::is_kernel_pool_available()
}

fn list_kwin() -> Vec<String> {
    if capability::is_permitted(&[Capability::SysAdmin]) && !has_automatic_private_displays() {
        // KWin refuses a process with capabilities, but dropping them now would break KMS.
        // The displays are enumerated again after the encoder probes
        return vec![String::new()];
    }
    list(Source::Kwin, Memory::System)
}

fn select() -> Option<()> {
    let capture = get_capture();
    let is_automatic = capture.is_empty();
    let is_x11 = linux_capture::is_x11_session();
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let mut captures = Vec::new();
    let has_kwin = || is_wayland && linux_capture::is_kwin_available() && !list_kwin().is_empty();
    let has_displays = |source| !list(source, Memory::System).is_empty();

    if (is_automatic || capture == "gamescope") && linux_capture::is_gamescope_available() {
        captures.push(Source::Gamescope);
        // SteamOS doesn't set it for user services
        linux_capture::import_x11_display();
        info!("Using Gamescope compositor capture for the current session.");
    }
    let mut has_compositor = !captures.is_empty();
    if is_automatic
        && captures.is_empty()
        && settings::get().video.virtual_display_mode != 0
        && linux_display::is_kernel_pool_available()
    {
        captures.push(Source::Kms);
        info!("Preferring KMS for managed virtual-display compatibility and low-latency capture.");
    }
    // Before the portal, which can ask the user. Gaming mode has Gamescope.
    if is_automatic && captures.is_empty() && is_steamos() && has_kwin() {
        captures.push(Source::Kwin);
        has_compositor = true;
        info!("Using KWin compositor capture for SteamOS Desktop Mode.");
    }
    if (is_automatic && captures.is_empty() || capture == "nvfbc") && has_displays(Source::Nvfbc) {
        captures.push(Source::Nvfbc);
    }
    if (is_automatic && captures.is_empty() || capture == "wlr")
        && is_wayland
        && has_displays(Source::Wlr)
    {
        captures.push(Source::Wlr);
    }
    if is_automatic && captures.is_empty() || capture == "kms" {
        let has_outputs = has_displays(Source::Kms);
        if has_outputs || capture == "kms" {
            captures.push(Source::Kms);
        }
        if !has_outputs && capture == "kms" {
            // The compositor can be paused, or a virtual display unused
            warn!(
                "KMS has no active capture output yet; retaining the requested backend for recovery."
            );
        }
    }
    // Also with NvFBC, for software encoders
    if (is_automatic && !has_compositor || capture == "x11") && is_x11 && has_displays(Source::X11)
    {
        captures.push(Source::X11);
    }
    if (capture == "portal" || is_automatic && !has_compositor && !captures.contains(&Source::Kms))
        && has_displays(Source::Portal)
    {
        captures.push(Source::Portal);
    }
    if (is_automatic && captures.is_empty() || capture == "kwin") && has_kwin() {
        captures.push(Source::Kwin);
    }

    if captures.is_empty() {
        error!("Unable to initialize capture method");
        return None;
    }
    *SOURCES.lock() = captures;
    egl::get_api().map(|_| ())
}

fn is_steamos() -> bool {
    fs::read_to_string("/etc/os-release")
        .is_ok_and(|release| release.lines().any(|line| line == "ID=steamos"))
}

/// Finds how to capture, false if there is no way
#[unsafe(no_mangle)]
extern "C" fn rust_linux_capture_select() -> bool {
    std::panic::catch_unwind(select).ok().flatten().is_some()
}

/// Writes every name separately
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_get_names(context: *mut c_void, write: WriteBytes) {
    let names = std::panic::catch_unwind(|| get_display_names(Memory::System)).unwrap_or_default();
    for name in names {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

/// The selected captures in the order they are used
const ORDER: [Source; 5] = [
    Source::Wlr,
    Source::Kms,
    Source::X11,
    Source::Portal,
    Source::Kwin,
];

pub fn get_display_names(memory: Memory) -> Vec<String> {
    if has_source(Source::Gamescope) {
        // Also when it's gone, so that opening it can fall back to regular displays
        return vec!["gamescope".into()];
    }
    if uses_nvfbc(memory) {
        return list(Source::Nvfbc, memory);
    }
    match ORDER.into_iter().find(|source| has_source(*source)) {
        Some(Source::Kwin) => list_kwin(),
        Some(source) => list(source, memory),
        None => Vec::new(),
    }
}

/// Those that can be captured without asking the user, empty if that can't be told in time
pub fn get_display_names_for_restore(
    timeout: Duration,
    is_allowed: &dyn Fn() -> bool,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    let is_valid = || Instant::now() < deadline && is_allowed();
    if !is_valid() || has_source(Source::Gamescope) {
        return Vec::new();
    }
    let Some(source) = ORDER.into_iter().find(|source| has_source(*source)) else {
        return Vec::new();
    };
    if source == Source::Portal {
        static WARNING: std::sync::Once = std::sync::Once::new();
        WARNING.call_once(|| {
            warn!(
                "Linux display restore: portal capture requires interactive discovery; preserving outputs because noninteractive capture readiness is unavailable."
            );
        });
        return Vec::new();
    }
    let bound = Bound {
        deadline,
        is_allowed,
    };
    let names = linux_capture::get_names(source, &Config::new(Memory::System), Some(&bound));
    if is_valid() { names } else { Vec::new() }
}

/// Opens a display with this source, if it can fill what the encoder reads
fn open(
    source: Source,
    memory: Memory,
    name: &str,
    config: &StreamConfig,
) -> Option<Arc<dyn Display>> {
    let is_supported = match source {
        Source::Kms | Source::Nvfbc | Source::Black | Source::Probe => true,
        Source::X11 | Source::Wlr => {
            matches!(memory, Memory::System | Memory::Vaapi | Memory::Cuda)
        }
        _ => matches!(
            memory,
            Memory::System | Memory::Vaapi | Memory::Cuda | Memory::Vulkan
        ),
    };
    if !is_supported {
        error!("Could not capture with {source:?} for an encoder that reads {memory:?} memory");
        return None;
    }
    if source == Source::Gamescope
        && config.is_ten_bit
        && !config.forces_sdr
        && !matches!(memory, Memory::Vaapi | Memory::Vulkan)
    {
        error!("[gamescope] HDR capture requires the VAAPI or Vulkan DMA-BUF path.");
        return None;
    }
    // The portal refuses processes with capabilities
    if source == Source::Portal
        && capability::is_permitted(&capability::ALL)
        && let Err(e) = capability::relinquish(&capability::ALL, false)
    {
        error!(
            "[portalgrab] Refusing portal capture after the permanent capability drop failed: {e}"
        );
        return None;
    }
    LinuxDisplay::open(source, memory, name, config)
}

pub fn open_display(
    memory: Memory,
    name: &str,
    config: &StreamConfig,
    _adapter: Option<AdapterId>,
    _pads_output: bool,
) -> Option<Arc<dyn Display>> {
    let name = &linux_display::get_capture_target(name);
    let capture = get_capture();
    let is_private = linux_display::is_private_output(name);
    if is_private && !capture.is_empty() && capture != "kms" {
        warn!(
            "Using explicitly selected capture method [{capture}] for a virtual display. KMS is recommended for maximum compatibility; other methods may not work properly and do not use Vibeshine's low-latency virtual-display capture."
        );
    }
    if is_private && capture.is_empty() && !has_source(Source::Kms) {
        info!("Capturing the private display through completed DRM frames.");
        let display = (!list(Source::Kms, memory).is_empty())
            .then(|| open(Source::Kms, memory, name, config))
            .flatten();
        if display.is_some() {
            info!("Screencasting private display [{name}] with KMS");
        } else {
            error!(
                "Direct KMS capture failed for private display [{name}]; select a different capture method explicitly to try compositor capture."
            );
        }
        return display;
    }
    if has_source(Source::Kms) {
        let display = open(Source::Kms, memory, name, config);
        if display.is_some() {
            info!("Screencasting with KMS");
        }
        return display;
    }

    let admin = [Capability::SysAdmin];
    if capability::is_permitted(&admin) {
        // KMS may still need it for private displays or instead of Gamescope
        let keeps_permitted = has_automatic_private_displays() || has_source(Source::Gamescope);
        if let Err(e) = capability::relinquish(&admin, keeps_permitted) {
            error!("Failed to drop CAP_SYS_ADMIN before compositor capture: {e}");
            return None;
        }
        debug!("Dropped CAP_SYS_ADMIN, still permitted: {keeps_permitted}");
    }

    if has_source(Source::Gamescope) {
        return open(Source::Gamescope, memory, name, config)
            .or_else(|| open_instead_of_gamescope(memory, config));
    }
    if uses_nvfbc(memory) {
        info!("Screencasting with NvFBC");
        return open(Source::Nvfbc, memory, name, config);
    }
    let source = ORDER.into_iter().find(|source| has_source(*source))?;
    info!("Screencasting with {source:?}");
    open(source, memory, name, config)
}

/// Captures the existing output, never a private one
fn open_instead_of_gamescope(memory: Memory, config: &StreamConfig) -> Option<Arc<dyn Display>> {
    let needs_hdr = config.is_ten_bit && !config.forces_sdr;
    let try_all = |source| {
        list(source, memory).into_iter().find_map(|name| {
            // The name has the card too if several cards have the connector
            let connector = name.rsplit(':').next().unwrap_or_default();
            if linux_display::is_private_output(connector)
                || linux_display::is_kernel_output(connector)
            {
                return None;
            }
            open(source, memory, &name, config).filter(|display| !needs_hdr || display.is_hdr())
        })
    };
    let mut display = try_all(Source::Kms);
    let mut used = "KMS";
    if display.is_none() && !needs_hdr && std::env::var_os("DISPLAY").is_some() {
        display = try_all(Source::X11);
        used = "X11";
    }
    if display.is_some() {
        warn!("Gamescope capture failed; using {used} capture for the existing display.");
    } else {
        error!("Gamescope and regular display capture are unavailable for the requested format.");
    }
    display
}

pub fn open_synthetic_display(
    memory: Memory,
    config: &StreamConfig,
    _adapter: Option<AdapterId>,
    is_black: bool,
) -> Option<Arc<dyn Display>> {
    if !is_black && (memory != Memory::Cuda || !cuda::IS_AVAILABLE) {
        return None;
    }
    let source = if is_black {
        Source::Black
    } else {
        Source::Probe
    };
    open(source, memory, "", config)
}

/// Finds the GPU of a connected display. It only reads what the kernel knows: asking the driver
/// can hang after the system slept.
pub fn find_render_node_with_display() -> Option<String> {
    let list = |directory: &Path| -> io::Result<Vec<String>> {
        let mut names = fs::read_dir(directory)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    };
    let is_node = |name: &str, prefix: &str| {
        name.strip_prefix(prefix).is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    let class = Path::new("/sys/class/drm");
    let entries = list(class).ok()?;
    entries
        .iter()
        .filter(|card| is_node(card, "card"))
        .filter(|card| {
            let prefix = format!("{card}-");
            (entries.iter().filter(|entry| entry.starts_with(&prefix))).any(|connector| {
                fs::read_to_string(class.join(connector).join("status"))
                    .is_ok_and(|status| status.trim() == "connected")
            })
        })
        // Virtual displays have no render node
        .filter_map(|card| list(&class.join(card).join("device/drm")).ok())
        .flatten()
        .filter(|node| is_node(node, "renderD"))
        .map(|node| format!("/dev/dri/{node}"))
        .find(|node| Path::new(node).exists())
}
