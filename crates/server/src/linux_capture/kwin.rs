//! Outputs that KWin streams without the portal

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, io, thread};

use log::{debug, error, info, warn};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};

use self::output_order::kde_output_order_v1::{self, KdeOutputOrderV1};
use self::screencast::zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1};
use self::screencast::zkde_screencast_unstable_v1::{Pointer, ZkdeScreencastUnstableV1};
use super::pipewire::{Depth, Request, Source};
use super::wayland::{Bound, Client, bind};
use super::{Config, Geometry};

mod output_order {
    use wayland_client;

    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        wayland_scanner::generate_interfaces!(
            "../../server/third-party/plasma-wayland-protocols/src/protocols/kde-output-order-v1.xml"
        );
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "../../server/third-party/plasma-wayland-protocols/src/protocols/kde-output-order-v1.xml"
    );
}

mod screencast {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!(
            "../../server/third-party/plasma-wayland-protocols/src/protocols/zkde-screencast-unstable-v1.xml"
        );
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "../../server/third-party/plasma-wayland-protocols/src/protocols/zkde-screencast-unstable-v1.xml"
    );
}

fn get_desktop_file_executable(path: &str) -> Option<String> {
    let contents = fs::read(path).ok()?;
    String::from_utf8_lossy(&contents)
        .lines()
        .find_map(|line| line.strip_prefix("Exec=").filter(|line| !line.is_empty()))
        .map(str::to_owned)
}

/// Creates the desktop file that lets this executable use the screencast interface
fn create_permission(prefix: &str, name: &str, executable: &str) -> io::Result<bool> {
    let applications = env::var_os("XDG_DATA_HOME")
        .filter(|path| !path.is_empty())
        .map(Into::into)
        .or_else(|| env::home_dir().map(|home| home.join(".local/share")))
        .ok_or_else(|| io::Error::other("no home directory"))?
        .join("applications");
    fs::create_dir_all(&applications)?;
    let prefix = applications.join(prefix).to_string_lossy().into_owned();
    let mut is_needed = true;
    for entry in fs::read_dir(&applications)? {
        let path = entry?.path().to_string_lossy().into_owned();
        if !path.starts_with(&prefix) {
            continue;
        }
        let entry = get_desktop_file_executable(&path).unwrap_or_default();
        if entry == executable {
            debug!("[kwingrab] Ignoring current temporary KWin wayland permission file: {path}");
            is_needed = false;
        } else if !entry.is_empty() && fs::exists(&entry).unwrap_or(true) {
            debug!(
                "[kwingrab] Ignoring other valid temporary KWin wayland permission file: {path}"
            );
        } else if let Err(e) = fs::remove_file(&path) {
            warn!(
                "[kwingrab] Failed to remove stale temporary KWin wayland permission file: {path} executable: {entry}: {e}"
            );
        } else {
            info!(
                "[kwingrab] Removed stale temporary KWin wayland permission file: {path} executable: {entry}"
            );
        }
    }
    if !is_needed {
        return Ok(false);
    }
    let time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let path = format!("{prefix}{time}.desktop");
    fs::write(
        &path,
        format!(
            "[Desktop Entry]\n\
             Exec={executable}\n\
             X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1\n\
             Type=Application\n\
             Name={name}-kwin-wayland-permission\n\
             Comment=Sunshine KWin screencast permission\n\
             NoDisplay=true\n"
        ),
    )?;
    info!(
        "[kwingrab] Created temporary KWin wayland permission file: {path} - Waiting 3 seconds for KDE to pick up new file."
    );
    thread::sleep(Duration::from_secs(3));
    Ok(true)
}

/// KWin looks for a desktop file of the executable. True if one had to be created
fn set_up_permission(name: &str) -> bool {
    static IS_CREATED: Mutex<Option<bool>> = Mutex::new(None);
    let mut is_created = IS_CREATED.lock().unwrap_or_else(PoisonError::into_inner);
    *is_created.get_or_insert_with(|| {
        let executable = fs::read_link("/proc/self/exe").unwrap_or_default();
        let executable = executable.to_string_lossy();
        let prefix = format!("{name}.kwin");
        let directories = env::var("XDG_DATA_DIRS")
            .ok()
            .filter(|directories| !directories.is_empty())
            .unwrap_or_else(|| "/usr/local/share/:/usr/share/".into());
        for directory in directories.split(':') {
            let path = format!("{directory}/applications/{prefix}.desktop");
            if get_desktop_file_executable(&path).is_some_and(|found| found == executable) {
                info!("[kwingrab] Found matching system KWin desktop permission file: {path}");
                return false;
            }
        }
        if env::var_os("KWIN_WAYLAND_NO_PERMISSION_CHECKS").is_some_and(|value| value == "1") {
            info!(
                "[kwingrab] No permission desktop file necessary. KWin permission system deactivated."
            );
            return false;
        }
        create_permission(&prefix, name, &executable).unwrap_or_else(|e| {
            error!("[kwingrab] Failed to create the KWin wayland permission file: {e}");
            false
        })
    })
}

#[derive(Clone, Default)]
struct Output {
    name: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Default)]
struct Session {
    outputs: Vec<(WlOutput, Output)>,
    /// Names of outputs
    order: Vec<String>,
    order_manager: Option<KdeOutputOrderV1>,
    screencast_manager: Option<ZkdeScreencastUnstableV1>,
    serial: Option<u64>,
    /// The node of the requested stream, or why there is none
    stream: Option<Result<u32, String>>,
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
        if interface == KdeOutputOrderV1::interface().name {
            state.order_manager = Some(bind(registry, name, version, queue, ()));
        } else if interface == ZkdeScreencastUnstableV1::interface().name {
            state.screencast_manager = Some(bind(registry, name, version, queue, ()));
        } else if interface == WlOutput::interface().name {
            // The names came with version 4
            let output = registry.bind(name, version.min(4), queue, state.outputs.len());
            state.outputs.push((output, Output::default()));
        } else {
            return;
        }
        debug!("[kwingrab] bound {interface}, available version {version}");
    }
}

impl Dispatch<WlOutput, usize> for Session {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let output = &mut state.outputs[index].1;
        match event {
            wl_output::Event::Geometry { x, y, .. } => (output.x, output.y) = (x, y),
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                (output.width, output.height) = (width, height);
            }
            wl_output::Event::Name { name } => output.name = name,
            _ => {}
        }
    }
}

impl Dispatch<KdeOutputOrderV1, ()> for Session {
    fn event(
        state: &mut Self,
        _: &KdeOutputOrderV1,
        event: kde_output_order_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let kde_output_order_v1::Event::Output { output_name } = event {
            state.order.push(output_name);
        }
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for Session {
    fn event(
        state: &mut Self,
        _: &ZkdeScreencastStreamUnstableV1,
        event: zkde_screencast_stream_unstable_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // Before the created event
            zkde_screencast_stream_unstable_v1::Event::Serial {
                object_serial_hi,
                object_serial_low,
            } => {
                let serial = u64::from(object_serial_hi) << 32 | u64::from(object_serial_low);
                debug!("[kwingrab] serial event, objectserial={serial}");
                state.serial = Some(serial).filter(|_| object_serial_low != u32::MAX);
            }
            zkde_screencast_stream_unstable_v1::Event::Created { node } => {
                debug!("[kwingrab] created event, node_id={node}");
                state.stream = Some(Ok(node));
            }
            zkde_screencast_stream_unstable_v1::Event::Failed { error } => {
                state.stream = Some(Err(error));
            }
            zkde_screencast_stream_unstable_v1::Event::Closed => {
                warn!("[kwingrab] stream closed by server");
                state.stream = Some(Err("stream closed by server".into()));
            }
        }
    }
}

delegate_noop!(Session: ZkdeScreencastUnstableV1);

fn connect(bound: Option<&Bound>) -> Option<Client<Session>> {
    let Ok(name) = env::var("WAYLAND_DISPLAY") else {
        error!("[kwingrab] WAYLAND_DISPLAY not set");
        return None;
    };
    let client = Client::connect(&name, Session::default(), bound).and_then(|mut client| {
        client.roundtrip(bound)?;
        // Of the outputs that the first one bound
        client.roundtrip(bound)?;
        Ok(client)
    });
    client
        .inspect_err(|e| error!("[kwingrab] cannot connect to Wayland display: {name}: {e}"))
        .ok()
}

pub(super) fn is_available() -> bool {
    connect(None).is_some_and(|client| client.state.order_manager.is_some())
}

pub(super) fn get_names(config: &Config, bound: Option<&Bound>) -> Vec<String> {
    // It may take seconds
    if bound.is_none() {
        set_up_permission(&config.application_id);
    }
    let Some(client) = connect(bound) else {
        return Vec::new();
    };
    let Session { outputs, order, .. } = client.state;
    let mut outputs: Vec<_> = outputs
        .into_iter()
        .map(|(_, output)| {
            let place = order.iter().position(|name| *name == output.name);
            (place.unwrap_or(order.len()), output)
        })
        .collect();
    outputs.sort_by_key(|(place, output)| (*place, output.x, output.y));
    outputs
        .into_iter()
        .map(|(place, Output { name, x, y, width, height })| {
            info!(
                "[kwingrab] Found output: {name} order: {place} position: {x}x{y} resolution: {width}x{height}"
            );
            name
        })
        .collect()
}

pub(super) fn open_stream(config: &Config) -> Option<(Request, Source)> {
    let is_permission_new = set_up_permission(&config.application_id);
    let mut client = connect(None)?;
    let session = &client.state;
    let name = &config.display_name;
    let found = session
        .outputs
        .iter()
        .find(|(_, output)| !name.is_empty() && output.name == *name);
    let Some((output, details)) = found.or(session.outputs.first()).cloned() else {
        error!("[kwingrab] no wl_output found");
        return None;
    };
    let Some(manager) = &session.screencast_manager else {
        error!(
            "[kwingrab] zkde_screencast_unstable_v1 not found in registry. {} or set KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 to fully disable permission checks.",
            if is_permission_new {
                "A new permission desktop file was automatically created but might not have been recognized yet. Try restarting sunshine"
            } else {
                "Check permission desktop file for sunshine binary"
            }
        );
        return None;
    };
    manager.stream_output(
        &output,
        Pointer::Embedded.into(),
        &client.queue.handle(),
        (),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let node = loop {
        if let Some(stream) = client.state.stream.take() {
            break stream
                .inspect_err(|e| error!("[kwingrab] stream_output failed: {e}"))
                .ok()?;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            error!("[kwingrab] timeout waiting for created event");
            return None;
        }
        client
            .dispatch(Some(remaining))
            .inspect_err(|e| error!("[kwingrab] Lost the Wayland display: {e}"))
            .ok()?;
    };
    info!("[kwingrab] stream created, PipeWire node {node}");
    let Output {
        name,
        x,
        y,
        width,
        height,
    } = details;
    if width <= 0 || height <= 0 {
        error!("[kwingrab] could not determine output dimensions");
        return None;
    }
    info!(
        "[kwingrab] Screencasting output name {name} position {x}x{y} resolution {width}x{height}"
    );
    let request = Request {
        remote: None,
        node: Some(node),
        serial: client.state.serial,
        geometry: Geometry {
            offset_x: x,
            offset_y: y,
            width,
            height,
            ..Geometry::default()
        },
        output_name: name,
        negotiates_max_rate: true,
        depth: Depth::Any,
        scaled_size: None,
        is_gamescope: false,
    };
    Some((
        request,
        Source::Compositor {
            _connection: client.connection,
        },
    ))
}
