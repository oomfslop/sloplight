//! The output of a Gamescope session

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::time::{Duration, Instant};

use log::{error, info, warn};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};

use self::hdr::vibeshine_capture_v1::{self, VibeshineCaptureV1};
use self::stream::gamescope_pipewire::{self, GamescopePipewire};
use super::pipewire::{Depth, Request, Source};
use super::wayland::{Bound, Client, bind};
use super::{Config, Display, Geometry, pipewire};
use crate::secure_open::open_at;

mod stream {
    use wayland_client;

    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        wayland_scanner::generate_interfaces!(
            "../../server/src/platform/linux/protocols/gamescope-pipewire.xml"
        );
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "../../server/src/platform/linux/protocols/gamescope-pipewire.xml"
    );
}

mod hdr {
    use wayland_client;

    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        wayland_scanner::generate_interfaces!(
            "../../server/src/platform/linux/protocols/vibeshine-capture-v1.xml"
        );
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "../../server/src/platform/linux/protocols/vibeshine-capture-v1.xml"
    );
}

/// The displays that SteamOS tells its session about
#[derive(Default)]
struct Environment {
    wayland: Option<String>,
    x11: Option<String>,
}

/// One path component, so that it can't lead out of the runtime directory
fn is_socket_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 107
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

/// Never a remote server
fn is_local_x11_display(name: &str) -> bool {
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    name.strip_prefix(':')
        .is_some_and(|name| match name.split_once('.') {
            Some((display, screen)) => is_number(display) && is_number(screen),
            None => is_number(name),
        })
}

fn read_environment() -> io::Result<Environment> {
    let runtime_dir =
        env::var_os("XDG_RUNTIME_DIR").filter(|path| path.as_encoded_bytes().starts_with(b"/"));
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(runtime_dir.ok_or(ErrorKind::NotFound)?)?;
    let user = unsafe { libc::geteuid() };
    if directory.metadata()?.uid() != user {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let flags = libc::O_RDONLY | libc::O_NONBLOCK;
    let file = open_at(
        directory.as_fd(),
        OsStr::new("gamescope-environment"),
        flags,
    )?;
    let attributes = file.metadata()?;
    if !attributes.is_file() || attributes.uid() != user {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let mut contents = Vec::new();
    let limit = 16 * 1024;
    file.take(limit + 1).read_to_end(&mut contents)?;
    if contents.len() as u64 > limit || contents.contains(&0) {
        return Err(ErrorKind::InvalidData.into());
    }

    let mut environment = Environment::default();
    let trim = |text: &str| text.trim_matches([' ', '\t', '\r']).to_owned();
    for line in String::from_utf8_lossy(&contents).split('\n') {
        let line = trim(line);
        let line = line.strip_prefix("export ").unwrap_or(&line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = trim(value);
        let unquoted = ['\'', '"'].iter().find_map(|&quote| {
            value
                .strip_prefix(quote)
                .and_then(|value| value.strip_suffix(quote))
        });
        let value = unquoted.unwrap_or(&value);
        let (display, is_valid) = match trim(key).as_str() {
            "GAMESCOPE_WAYLAND_DISPLAY" => (&mut environment.wayland, is_socket_name(value)),
            "DISPLAY" => (&mut environment.x11, is_local_x11_display(value)),
            _ => continue,
        };
        // It's ambiguous which one of duplicates is meant
        if !is_valid || display.replace(value.to_owned()).is_some() {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(environment)
}

fn find_wayland_display() -> Option<String> {
    env::var("GAMESCOPE_WAYLAND_DISPLAY")
        .ok()
        .filter(|name| is_socket_name(name))
        .or_else(|| read_environment().ok()?.wayland)
}

/// Uses the X11 display of the session too. Only once Gamescope was found
#[unsafe(no_mangle)]
extern "C" fn rust_linux_import_gamescope_x11_display() {
    let Ok(Environment {
        wayland: Some(wayland),
        x11: Some(x11),
    }) = read_environment()
    else {
        return;
    };
    if find_wayland_display() == Some(wayland) {
        unsafe { env::set_var("DISPLAY", OsString::from(x11)) };
    }
}

#[derive(Default)]
struct Session {
    outputs: Vec<WlOutput>,
    size: (i32, i32),
    stream: Option<GamescopePipewire>,
    hdr: Option<VibeshineCaptureV1>,
    node: Option<u32>,
    /// The node and the profile of its HDR
    hdr_profile: Option<(u32, u32)>,
}

impl Dispatch<WlRegistry, ()> for Session {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        if interface == GamescopePipewire::interface().name {
            state.stream = Some(bind(registry, name, version, queue, ()));
        } else if interface == VibeshineCaptureV1::interface().name {
            state.hdr = Some(bind(registry, name, version, queue, ()));
        } else if interface == WlOutput::interface().name {
            state.outputs.push(bind(registry, name, version, queue, ()));
        }
    }
}

impl Dispatch<WlOutput, ()> for Session {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            flags: WEnum::Value(flags),
            width,
            height,
            ..
        } = event
            && flags.contains(wl_output::Mode::Current)
            && width > 0
            && height > 0
            && i64::from(width) * i64::from(height)
                > i64::from(state.size.0) * i64::from(state.size.1)
        {
            state.size = (width, height);
        }
    }
}

impl Dispatch<GamescopePipewire, ()> for Session {
    fn event(
        state: &mut Self,
        _: &GamescopePipewire,
        event: gamescope_pipewire::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let gamescope_pipewire::Event::StreamNode { node_id } = event;
        state.node = Some(node_id).filter(|&node| node != u32::MAX);
    }
}

impl Dispatch<VibeshineCaptureV1, ()> for Session {
    fn event(
        state: &mut Self,
        _: &VibeshineCaptureV1,
        event: vibeshine_capture_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let vibeshine_capture_v1::Event::Hdr10Profile { node_id, profile } = event;
        state.hdr_profile = Some((node_id, profile));
    }
}

fn connect(display: &str) -> io::Result<(Client<Session>, u32)> {
    let get_bound = || Bound {
        deadline: Instant::now() + Duration::from_millis(1500),
        is_allowed: &|| true,
    };
    let mut client = Client::connect(display, Session::default(), Some(&get_bound()))?;
    client.roundtrip(Some(&get_bound()))?;
    // The interfaces send their events by the time of the second one
    client.roundtrip(Some(&get_bound()))?;
    let node = client.state.node.ok_or_else(|| {
        io::Error::other("gamescope_pipewire v1 did not advertise a PipeWire node")
    })?;
    Ok((client, node))
}

pub(super) fn is_available() -> bool {
    find_wayland_display().is_some_and(|display| connect(&display).is_ok())
}

/// The size Gamescope scales an output to: even, and with its aspect ratio
fn get_scaled_size(requested: (i32, i32), native: (i32, i32)) -> (i32, i32) {
    let requested = (requested.0 as u64, requested.1 as u64);
    let native = (native.0 as u64, native.1 as u64);
    let (width, height) = if requested.0 * native.1 <= requested.1 * native.0 {
        let width = requested.0.min(native.0);
        (width, (width * native.1).div_ceil(native.0))
    } else {
        let height = requested.1.min(native.1);
        ((height * native.0).div_ceil(native.1), height)
    };
    (
        width.next_multiple_of(2) as i32,
        height.next_multiple_of(2) as i32,
    )
}

fn open_stream(config: &Config, display: &str) -> Option<(Request, Source, bool)> {
    let name = &config.display_name;
    if !matches!(name.as_str(), "" | "gamescope") {
        error!("[gamescope] Unknown display name '{name}'");
        return None;
    }
    let (client, node) = connect(display)
        .inspect_err(|e| error!("[gamescope] Could not use Wayland display '{display}': {e}"))
        .ok()?;
    // The contract of the first profile; others mean something else
    let has_hdr = client.state.hdr_profile == Some((node, 1));
    if config.wants_hdr && !has_hdr {
        error!(
            "[gamescope] HDR requires the version-matched Vibeshine capture extension; this compositor exposes SDR only."
        );
        return None;
    }
    let native = client.state.size;
    let width = if config.width > 0 {
        config.width
    } else {
        native.0
    };
    let height = if config.height > 0 {
        config.height
    } else {
        native.1
    };
    if width <= 0 || height <= 0 {
        return None;
    }
    let is_size_known = native.0 > 0;
    if is_size_known && (width > native.0 || height > native.1) {
        warn!(
            "[gamescope] Stock Gamescope cannot render a capture larger than its main output (requested {width}x{height}, output {}x{}); PipeWire negotiation will use the compositor-supported size",
            native.0, native.1
        );
    } else {
        info!(
            "[gamescope] Requesting compositor-side capture bounds {width}x{height} without changing the physical output mode (stock Gamescope preserves output aspect ratio)"
        );
    }
    let request = Request {
        remote: None,
        node: Some(node),
        serial: None,
        geometry: Geometry {
            width,
            height,
            ..Geometry::default()
        },
        output_name: String::new(),
        negotiates_max_rate: false,
        // Never let failed HDR fall back to 8 bits
        depth: if config.wants_hdr {
            Depth::Hdr10
        } else {
            Depth::Sdr
        },
        scaled_size: is_size_known.then(|| get_scaled_size((width, height), native)),
        is_gamescope: true,
    };
    Some((
        request,
        Source::Compositor {
            _connection: client.connection,
        },
        has_hdr,
    ))
}

pub(super) fn open(config: &Config) -> Option<Display> {
    let Some(wayland_display) = find_wayland_display() else {
        error!("[gamescope] GAMESCOPE_WAYLAND_DISPLAY was not found for the current session");
        return None;
    };
    let mut has_hdr = false;
    let mut display = pipewire::open(config, Some(&wayland_display), || {
        let (request, source, found_hdr) = open_stream(config, &wayland_display)?;
        has_hdr = found_hdr;
        Some((request, source))
    })?;
    display.info.refuses_hdr = !has_hdr;
    if config.wants_hdr && !display.source.is_hdr() {
        error!("[gamescope] HDR negotiation did not produce 10-bit BT.2020/PQ full-range pixels.");
        return None;
    }
    info!(
        "[gamescope] Using {}",
        if config.wants_hdr {
            "verified HDR10 capture extension"
        } else {
            "SDR capture"
        }
    );
    Some(display)
}
