//! Remote Monitor on the platform's displays: the desktop around a client's display, its exact
//! capture output, and the cleanup of displays nobody owns

#[cfg(windows)]
use std::collections::BTreeMap;

use std::ffi::c_char;

use log::{info, warn};
use serde_json::Value;

use crate::process::Lifecycle;
use crate::remote_session::{self, Role};
#[cfg(any(windows, target_os = "linux"))]
use crate::settings;
use crate::topology::{self, Mode, MonitorState, Node};
use crate::{launch, process, to_str};

/// The displays as libdisplaydevice's JSON, none if they can't be queried
fn list_devices(full: bool) -> Option<Vec<Value>> {
    #[cfg(windows)]
    return Some(
        crate::displays::enumerate_devices(full)
            .iter()
            .map(|device| serde_json::to_value(device).unwrap())
            .collect(),
    );
    #[cfg(target_os = "linux")]
    return match crate::linux_display::enumerate_devices(full)? {
        Value::Array(devices) => Some(devices),
        _ => None,
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = full;
        None
    }
}

/// The web UI's display list
pub fn describe_devices(full: bool) -> Value {
    let mut devices = list_devices(full).unwrap_or_default();
    if cfg!(windows) && !full {
        devices.retain(|device| !device["info"].is_null());
    }
    devices.into()
}

fn get_text<'a>(device: &'a Value, key: &str) -> &'a str {
    device[key].as_str().unwrap_or_default()
}

fn get_int(value: &Value) -> i32 {
    value.as_i64().unwrap_or_default() as i32
}

/// The baseline of the Devices page, unless managed displays own it
pub fn refresh_idle_baseline() {
    // An inventory read must not replace a live stream's captured baseline.
    if cfg!(windows) && !topology::get_managed_client_ids().is_empty() {
        return;
    }
    let mut nodes = Vec::new();
    for device in list_devices(true).unwrap_or_default() {
        let (id, label) = (
            get_text(&device, "device_id"),
            get_text(&device, "friendly_name"),
        );
        if id.is_empty() {
            continue;
        }
        #[cfg(target_os = "linux")]
        if crate::linux_display::is_private_output(id) {
            continue;
        }
        if !cfg!(target_os = "linux") && label.to_ascii_lowercase().contains("virtual display") {
            continue;
        }
        let info = &device["info"];
        if info.is_null() {
            if cfg!(windows) {
                continue;
            }
            warn!(
                "Remote display layout could not refresh physical monitor baseline: {id} is disabled"
            );
            return;
        }
        let mut node = Node {
            id: id.into(),
            label: label.into(),
            physical: true,
            active: true,
            primary: info["primary"] == true,
            ..Default::default()
        };
        if cfg!(windows) {
            // The coordinator may later apply this baseline
            node.device_id = id.into();
            node.preexisting = true;
            node.x = get_int(&info["origin_point"]["x"]);
            node.y = get_int(&info["origin_point"]["y"]);
            node.configured_mode.width = get_int(&info["resolution"]["width"]);
            node.configured_mode.height = get_int(&info["resolution"]["height"]);
        }
        nodes.push(node);
    }
    // Rechecks ownership under the coordinator lock: a stream may have started
    // while the Devices page was enumerating displays.
    topology::refresh_idle_physical_baseline(nodes);
}

/// A number, or a fraction with 0 for a zero denominator
#[cfg(any(windows, target_os = "linux"))]
fn get_float(value: &Value) -> f64 {
    let value = &value["value"];
    value.as_f64().unwrap_or_else(|| {
        let part = |name: &str| value[name].as_f64().unwrap_or_default();
        if part("denominator") == 0.0 {
            0.0
        } else {
            part("numerator") / part("denominator")
        }
    })
}

#[cfg(windows)]
fn is_managed_output(output: &str) -> bool {
    crate::dhhost::is_virtual_display_output(output)
}

#[cfg(target_os = "linux")]
fn is_managed_output(output: &str) -> bool {
    crate::linux_display::is_private_output(output)
}

#[cfg(windows)]
fn is_same_output(a: &str, b: &str) -> bool {
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

#[cfg(target_os = "linux")]
fn is_same_output(a: &str, b: &str) -> bool {
    a == b
}

/// Takes the desktop a client's display extends: the physical displays, or the one an active
/// stream captures
pub fn refresh_baseline(extend_active_stream: bool) {
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = extend_active_stream;
    #[cfg(any(windows, target_os = "linux"))]
    {
        let Some(devices) = list_devices(cfg!(target_os = "linux")) else {
            return;
        };
        let active_output = if extend_active_stream {
            settings::get_active_output().to_str()
        } else {
            String::new()
        };
        let managed_clients = topology::get_managed_client_ids();
        let streams_managed = !active_output.is_empty() && is_managed_output(&active_output);
        let managed_devices: Vec<String> = managed_clients
            .iter()
            .filter(|_| streams_managed)
            .filter_map(|client| {
                #[cfg(windows)]
                return launch::resolve_stable_device_id(client, &active_output, "");
                #[cfg(target_os = "linux")]
                crate::linux_display::get_client_output(client)
            })
            .collect();
        let active_client = process::get_active_game().client_uuid;
        let owner_already_managed = managed_clients.contains(&active_client);
        let mut baseline = Vec::new();
        for device in &devices {
            let info = &device["info"];
            let (id, display_name) = (
                get_text(device, "device_id"),
                get_text(device, "display_name"),
            );
            if id.is_empty() || display_name.is_empty() || info.is_null() {
                continue;
            }
            let managed = is_managed_output(id);
            if managed {
                // A managed output is a baseline anchor only when another stream captures that exact
                // output: the coordinator emits its own owners, and first-connection Remote Monitor
                // ignores the global virtual display preferences.
                if !streams_managed
                    || !(is_same_output(id, &active_output)
                        || is_same_output(display_name, &active_output))
                    || managed_devices
                        .iter()
                        .any(|managed| is_same_output(managed, id))
                {
                    continue;
                }
            } else if streams_managed {
                // An existing managed stream defines the desktop being extended; don't bring back the
                // physical outputs it replaced
                continue;
            }
            let (width, height) = (
                get_int(&info["resolution"]["width"]),
                get_int(&info["resolution"]["height"]),
            );
            let name = get_text(device, "friendly_name");
            let mut node = Node {
                id: if managed && !active_client.is_empty() {
                    let suffix = if owner_already_managed {
                        ":streamed"
                    } else {
                        ""
                    };
                    format!("{active_client}{suffix}")
                } else {
                    id.into()
                },
                device_id: id.into(),
                label: if name.is_empty() { display_name } else { name }.into(),
                preexisting: true,
                physical: !managed,
                active: true,
                primary: info["primary"] == true,
                x: get_int(&info["origin_point"]["x"]),
                y: get_int(&info["origin_point"]["y"]),
                configured_mode: Mode {
                    width,
                    height,
                    refresh_hz: get_float(&info["refresh_rate"]).round() as i32,
                    hdr: info["hdr_state"] == "Enabled",
                },
                ..Default::default()
            };
            if cfg!(target_os = "linux") {
                let scale = get_float(&info["resolution_scale"]).max(0.01);
                node.layout_width = Some((f64::from(width) / scale).round() as i32);
                node.layout_height = Some((f64::from(height) / scale).round() as i32);
            }
            baseline.push(node);
        }
        topology::set_physical_baseline(baseline);
    }
}

pub fn activate(client: &str, label: &str, mode: Mode, generation: u64) -> MonitorState {
    if !cfg!(any(windows, target_os = "linux")) {
        return MonitorState::retry("Remote Monitor topology is not ready.");
    }
    if mode.width <= 0 || mode.height <= 0 || mode.refresh_hz <= 0 {
        return MonitorState::retry("Remote Monitor requested an invalid display mode.");
    }
    refresh_baseline(launch::has_stream_activity());
    topology::activate_or_resume(client, label, mode, generation)
}

pub fn release(client: &str, generation: u64, reason: &str) -> bool {
    if !cfg!(any(windows, target_os = "linux")) {
        return false;
    }
    let released = topology::release_monitor(client, generation, reason);
    if cfg!(windows) && !released {
        warn!(
            "Remote Monitor: release incomplete for client '{client}' (generation={generation}, reason={reason}); ownership retained for retry."
        );
    }
    released
}

/// Forgets the owners whose monitor is gone
pub fn reconcile_owners() {
    for (client, generation) in remote_session::get_monitor_owners() {
        if !topology::snapshot_monitor(&client, generation).accepted {
            remote_session::forget_owner(&client, Role::Monitor, generation);
        }
    }
}

pub fn shutdown() {
    #[cfg(target_os = "linux")]
    topology::shutdown(crate::linux_display::is_preserving_for_shutdown());
    #[cfg(not(target_os = "linux"))]
    topology::shutdown(false);
}

/// Restores the desktop once no stream or client owns a display. Takes the lifecycle gate held.
pub fn cleanup_idle_displays() {
    if !cfg!(any(windows, target_os = "linux")) {
        return;
    }
    let Some(_activity) = process::enter_activity() else {
        return;
    };
    topology::release_drained_normal_game_identities();
    reconcile_owners();
    // Double-sampled around the activity snapshot, so a display cleanup starting or ending
    // meanwhile isn't missed
    #[cfg(windows)]
    let busy = crate::dhhost::is_cleanup_in_progress()
        || launch::has_stream_activity()
        || crate::dhhost::is_cleanup_in_progress();
    #[cfg(not(windows))]
    let busy = launch::has_stream_activity();
    if busy {
        info!(
            "Skipping {} cleanup because a streaming session is active or stopping.",
            if cfg!(windows) {
                "virtual display"
            } else {
                "Linux private-display"
            }
        );
        return;
    }
    // The shared finalizer also retries configured physical restoration
    // for a paused normal owner without granting generic display cleanup.
    // Re-run it after each owner release so the final release consumes a
    // queued app REVERT exactly once. If no shared finalization is armed,
    // fall back to the bounded cancel cleanup path.
    if launch::finalize_shared_runtime("managed_display_owner_release", false) {
        return;
    }
    #[cfg(windows)]
    {
        use crate::dhhost;
        if !topology::is_generic_cleanup_allowed() {
            info!(
                "Deferring virtual display cleanup until the remaining managed client display sessions release ownership."
            );
            return;
        }
        let force_restore = process::consume_deferred_display_revert();
        let _cleanup = process::reserve_cleanup();
        if dhhost::enumerate_virtual_displays()
            .iter()
            .any(|display| display.is_active)
        {
            let restore =
                force_restore || settings::get().video.dd.config_revert_on_disconnect;
            dhhost::run_cleanup("cancel", restore, None, false, false);
        } else if force_restore {
            dhhost::revert(true, false, false, false, false);
        } else {
            log::debug!(
                "Skipping virtual display cleanup after cancel because no active virtual display exists."
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        if topology::has_live_managed_client() {
            info!(
                "Deferring Linux private-display cleanup until the remaining managed client identities release ownership."
            );
            return;
        }
        crate::linux_display::revert();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_monitor_release(
    client: *const c_char,
    generation: u64,
    reason: *const c_char,
) -> bool {
    release(&to_str(client), generation, &to_str(reason))
}

#[unsafe(no_mangle)]
extern "C" fn rust_monitor_reconcile_owners() {
    reconcile_owners();
}

#[unsafe(no_mangle)]
extern "C" fn rust_monitor_shutdown() {
    shutdown();
}

/// Takes the lifecycle gate itself
#[unsafe(no_mangle)]
extern "C" fn rust_monitor_cleanup_idle() {
    let Some(_activity) = process::enter_activity() else {
        return;
    };
    let _lifecycle = Lifecycle::lock();
    cleanup_idle_displays();
}

/// Whether an earlier display change may still be running, which keeps the outputs as they are
#[unsafe(no_mangle)]
extern "C" fn rust_monitor_are_changes_fenced() -> bool {
    topology::are_mutations_fenced()
}

/// How the coordinator changes the displays; each is none where the platform lacks it
pub struct Platform {
    pub create_or_reclaim: fn(client: &str, label: &str, mode: &Mode) -> bool,
    /// May downgrade the requested state, like HDR, once the output was reclaimed
    pub resolve_mode: Option<fn(client: &str, mode: &mut Mode)>,
    pub apply_composed_topology: fn(nodes: &[Node]) -> bool,
    /// The exact shared output's actual geometry, without changing it
    pub observe_shared_mode: Option<fn(client: &str) -> Option<Mode>>,
    /// The effective color state once the output is active in the composed topology
    pub finalize_mode: Option<fn(client: &str, mode: &mut Mode, allow_mutation: bool) -> bool>,
    /// The exact target's capture output once it has the mode
    pub get_exact_output: fn(client: &str, mode: &Mode) -> Option<String>,
    pub remove_owned_display: fn(client: &str) -> bool,
    pub get_capacity: fn() -> usize,
    /// Removes the caller's output even when the remaining topology can't apply
    pub terminate_owned_display: Option<fn(client: &str) -> bool>,
}

#[cfg(not(any(windows, target_os = "linux")))]
pub static PLATFORM: Option<Platform> = None;

#[cfg(target_os = "linux")]
pub static PLATFORM: Option<Platform> = Some(Platform {
    create_or_reclaim: |client, _, _| crate::linux_display::reserve_remote(client),
    resolve_mode: Some(|client, mode| {
        use crate::linux_display::{RemoteHdrPolicy, resolve_remote_hdr};
        // The HDR choice of the session display mode parsing, on the coordinator's effective copy
        let video = settings::get().video;
        let policy = if launch::is_rtx_hdr_enabled() {
            RemoteHdrPolicy::Off
        } else if video.dd.wa.dummy_plug_hdr10 {
            RemoteHdrPolicy::On
        } else if video.dd.hdr_option == 0 {
            RemoteHdrPolicy::Preserve
        } else {
            RemoteHdrPolicy::Requested
        };
        mode.hdr = resolve_remote_hdr(client, mode.hdr, policy);
    }),
    apply_composed_topology: |nodes| {
        let nodes = serde_json::to_value(nodes).and_then(serde_json::from_value);
        match nodes {
            Ok(nodes) => crate::linux_display::apply_remote_topology(nodes),
            Err(e) => {
                log::error!("Linux Remote Monitor: malformed composed topology: {e}");
                false
            }
        }
    },
    observe_shared_mode: None,
    finalize_mode: None,
    get_exact_output: |client, mode| {
        let mode = crate::linux_display::RemoteMode {
            width: mode.width,
            height: mode.height,
            refresh_hz: mode.refresh_hz,
            hdr: mode.hdr,
        };
        crate::linux_display::get_remote_capture_output(client, &mode)
    },
    remove_owned_display: crate::linux_display::remove_remote,
    get_capacity: || {
        (settings::get().video.virtual_display_max_clients as usize)
            .min(crate::linux_display::get_client_output_capacity())
    },
    terminate_owned_display: None,
});

#[cfg(windows)]
pub static PLATFORM: Option<Platform> = Some(Platform {
    create_or_reclaim: launch::create_monitor_display,
    resolve_mode: None,
    apply_composed_topology,
    observe_shared_mode: Some(|client| {
        let expected = launch::resolve_stable_device_id(client, "", "")?;
        let device = find_active_device(&expected)?;
        let mode = get_device_mode(&device)?;
        (mode.width > 0 && mode.height > 0 && mode.refresh_hz > 0).then_some(mode)
    }),
    finalize_mode: Some(|client, mode, allow_mutation| {
        let verified = launch::resolve_stable_device_id(client, "", "").is_some_and(|device| {
            crate::vdisplay::enter_mutation().is_some_and(|_scope| {
                !device.is_empty()
                    && crate::displays::apply_hdr_state(&device, mode.hdr, allow_mutation)
            })
        });
        if !verified {
            // Neither HDR nor SDR may be published from an unverified state.
            warn!("Remote Monitor: requested target HDR state could not be verified.");
        }
        verified
    }),
    get_exact_output,
    remove_owned_display: launch::remove_virtual_display,
    get_capacity: || settings::get().video.virtual_display_max_clients as usize,
    terminate_owned_display: Some(|client| {
        // This native removal cancels recovery for this exact screen. It
        // neither depends on restoring the desktop nor removes peer screens.
        let removed = launch::remove_virtual_display(client);
        if !removed {
            log::error!(
                "Remote Monitor: terminal screen removal failed for client '{client}'; ownership retained for retry."
            );
        }
        removed
    }),
});

/// The device if it's the only active one with the ID
#[cfg(windows)]
fn find_active_device(id: &str) -> Option<display::types::EnumeratedDevice> {
    let mut devices = crate::displays::enumerate_devices(false)
        .into_iter()
        .filter(|device| {
            is_same_output(&device.device_id, id)
                && device.info.is_some()
                && !device.display_name.is_empty()
        });
    devices.next().filter(|_| devices.next().is_none())
}

#[cfg(windows)]
fn get_device_mode(device: &display::types::EnumeratedDevice) -> Option<Mode> {
    let info = serde_json::to_value(device.info.as_ref()?).unwrap();
    Some(Mode {
        width: get_int(&info["resolution"]["width"]),
        height: get_int(&info["resolution"]["height"]),
        refresh_hz: get_float(&info["refresh_rate"]).round() as i32,
        hdr: false,
    })
}

#[cfg(windows)]
fn apply_composed_topology(nodes: &[Node]) -> bool {
    use display::types::Point;

    let mut topology = crate::dhhost::get_physical_topology();
    let mut monitor_positions = BTreeMap::new();
    let mut primary_device = String::new();
    for node in nodes {
        let device_id = if !node.physical && !node.preexisting {
            match launch::resolve_stable_device_id(&node.id, "", "") {
                Some(device_id) => device_id,
                None => return false,
            }
        } else if node.device_id.is_empty() {
            node.id.clone()
        } else {
            node.device_id.clone()
        };
        if !topology
            .iter()
            .flatten()
            .any(|id| is_same_output(id, &device_id))
        {
            topology.push(vec![device_id.clone()]);
        }
        if node.primary {
            primary_device.clone_from(&device_id);
        }
        monitor_positions.entry(device_id).or_insert(Point {
            x: node.x,
            y: node.y,
        });
    }
    // A remote-monitor composition, never a stream APPLY or REVERT
    crate::dhhost::apply_remote_topology(&serde_json::json!({
        "topology": topology,
        "monitor_positions": monitor_positions,
        "primary_device": primary_device,
    }))
}

#[cfg(windows)]
fn get_exact_output(client: &str, mode: &Mode) -> Option<String> {
    let expected = launch::resolve_stable_device_id(client, "", "")?;
    let device = crate::displays::enumerate_devices(false)
        .into_iter()
        .find(|device| {
            is_same_output(&device.device_id, &expected)
                && device.info.is_some()
                && !device.display_name.is_empty()
        })?;
    let actual = get_device_mode(&device)?;
    if (actual.width, actual.height, actual.refresh_hz)
        != (mode.width, mode.height, mode.refresh_hz)
    {
        return None;
    }
    let output = launch::get_capture_outputs()
        .into_iter()
        .find(|output| is_same_output(output, &device.display_name))?;
    // A user HDR preference is not proof of the effective DXGI capture
    // color state. Wait briefly for the exact target to settle.
    for _ in 0..30 {
        if launch::get_capture_output_hdr_state(&output) == Some(mode.hdr) {
            return Some(output);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}
