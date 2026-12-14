//! GameStream /launch and /resume: the launch session they build, prepare a display for and
//! admit to RTSP

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CString, c_char, c_void};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use log::{debug, error, info, warn};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::apps_api::write_bytes;
use crate::http::{HttpRequest, RawStr};
use crate::remote_session::{self, Control, Role};
use crate::{WriteBytes, audio, clients, nvhttp};

const DISABLED: u8 = 0;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
const SHARED: u8 = 2;
#[cfg_attr(not(windows), allow(dead_code))]
const EXCLUSIVE: u8 = 0;
const VERIFY_ONLY: u8 = 1;
const ENSURE_ACTIVE: u8 = 2;
const ENCRYPTION_MODE_MANDATORY: i32 = 2;

#[repr(C)]
#[derive(Default)]
struct RawActiveGame {
    has_active_app: bool,
    /// The launch start in nanoseconds, 0 without an app
    generation: u64,
    normal_vdd_identity_token: u64,
}

struct ActiveGame {
    raw: RawActiveGame,
    client_uuid: String,
}

#[repr(C)]
#[derive(Default)]
struct RawMonitorState {
    accepted: bool,
    ready: bool,
    retryable: bool,
    hdr_enabled: bool,
}

#[repr(C)]
#[derive(Default)]
struct RawReservation {
    accepted: bool,
    newly_reserved: bool,
    token: u64,
}

/// The C++ launch and resume use; called on the route worker with the stream lifecycle gate held
#[repr(C)]
pub struct Platform {
    get_active_game:
        unsafe extern "C" fn(game: *mut RawActiveGame, context: *mut c_void, write: WriteBytes),
    get_current_app_id: extern "C" fn() -> i32,
    /// {id, uuid, name, cmd, virtual_screen, remote_monitor_profile, prefer_10bit_sdr?, gen1_framegen_fix,
    /// gen2_framegen_fix, frame_generation_enabled, lossless_scaling_framegen, lossless_scaling_target_fps?,
    /// lossless_scaling_rtss_limit?, frame_generation_provider, virtual_display_mode?, virtual_display_layout?,
    /// dd_configuration_option?, output_name_override?, config_overrides}
    resolve_app: unsafe extern "C" fn(
        id: RawStr,
        uuid: RawStr,
        context: *mut c_void,
        write: WriteBytes,
    ) -> bool,
    /// proc::proc.execute with the lifecycle gate and config read gate held; 0 or an HTTP status
    execute: unsafe extern "C" fn(app_id: i32, session: *const RawLaunchSession) -> i32,
    /// proc::proc.terminate with the lifecycle gate held
    terminate_app: extern "C" fn(config_read_gate_held: bool),
    /// {sunshine_name, output_name, virtual_display_mode, virtual_display_layout, configuration_option,
    /// hdr_request_override, virtual_display_scale_percent, config_revert_on_disconnect,
    /// terminate_on_first_request, confirm_app_replacement, refresh_multiplier, fixed_refresh_millihz,
    /// vrr_fixed_refresh_millihz, rtx_hdr, windows_build}
    get_config: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    /// Merges JSON objects of raw config values in order, like config::merge_config_overrides
    merge_overrides: unsafe extern "C" fn(layers: RawStr, context: *mut c_void, write: WriteBytes),
    are_overrides_compatible: unsafe extern "C" fn(overrides: RawStr) -> bool,
    get_runtime_overrides: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    set_runtime_overrides: unsafe extern "C" fn(overrides: RawStr),
    /// config::apply_config_now; capture runs before a display mutation
    apply_config: unsafe extern "C" fn(
        context: *mut c_void,
        capture: unsafe extern "C" fn(context: *mut c_void),
    ),
    mark_deferred_reload: extern "C" fn(),
    enter_apply_gate: extern "C" fn() -> *mut c_void,
    leave_apply_gate: unsafe extern "C" fn(gate: *mut c_void),
    record_active_adapter_config: extern "C" fn(),
    /// null clears it
    set_output_override: unsafe extern "C" fn(output: *const c_char),
    get_output_override: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes) -> bool,
    get_active_output: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    get_guide_button:
        unsafe extern "C" fn(app: RawStr, client: RawStr, key: *mut i32, controller: *mut i32),
    has_stream_activity: extern "C" fn(expire_pending: bool) -> bool,
    disconnect_game_sessions: extern "C" fn() -> bool,
    release_terminated_game_displays: extern "C" fn(),
    disconnect_role: unsafe extern "C" fn(client: RawStr, role: u8, generation: u64) -> bool,
    /// Copies the session and takes the holds; false when the pending admission rejects it
    raise: unsafe extern "C" fn(
        session: *const RawLaunchSession,
        audio: *mut Hold,
        power: *mut Hold,
    ) -> bool,
    arm_shared_runtime_cleanup: unsafe extern "C" fn(guid: *const [u8; 16]),
    set_vulkan_hdr_pending: extern "C" fn(active: bool),
    /// Writes the output, then the error
    activate_monitor: unsafe extern "C" fn(
        client: RawStr,
        label: RawStr,
        mode: RawStr,
        hdr: bool,
        generation: u64,
        state: *mut RawMonitorState,
        context: *mut c_void,
        write: WriteBytes,
    ),
    release_monitor: unsafe extern "C" fn(client: RawStr, generation: u64, reason: RawStr) -> bool,
    /// cleanup_virtual_display_if_idle_locked
    cleanup_idle_display: extern "C" fn(),
    /// host_stream_control::activity_guard_t, null when host end-stream cleanup runs
    enter_activity: extern "C" fn() -> *mut c_void,
    leave_activity: unsafe extern "C" fn(activity: *mut c_void),
    get_encryption_mode: unsafe extern "C" fn(address: RawStr) -> i32,
    /// The RTSP address of the local address, `address:port`
    get_rtsp_address: unsafe extern "C" fn(local: RawStr, context: *mut c_void, write: WriteBytes),
    /// platf::display_names(), one write each
    get_capture_outputs: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    /// True if it failed
    probe_encoders: extern "C" fn() -> bool,
    has_successful_encoder_probe: extern "C" fn() -> bool,
    is_virtual_display_ready: extern "C" fn() -> bool,
    reserve_identity: unsafe extern "C" fn(
        client: RawStr,
        name: RawStr,
        width: i32,
        height: i32,
        fps: i32,
        hdr: bool,
        reservation: *mut RawReservation,
    ),
    rollback_identity: unsafe extern "C" fn(client: RawStr, token: u64) -> bool,
    /// remote_display_topology protected Remote Monitor clients (false) or managed clients (true), one write each
    get_topology_clients:
        unsafe extern "C" fn(managed: bool, context: *mut c_void, write: WriteBytes),
    reapply_topology: extern "C" fn() -> bool,
    is_generic_cleanup_allowed: extern "C" fn() -> bool,
    refresh_monitor_baseline: extern "C" fn(extend_active_stream: bool),
    #[cfg(windows)]
    windows: WindowsPlatform,
}

#[repr(C)]
#[cfg(windows)]
struct WindowsPlatform {
    reserve_cleanup: extern "C" fn() -> *mut c_void,
    release_cleanup: unsafe extern "C" fn(reservation: *mut c_void),
    cancel_paused_display_cleanup: extern "C" fn(),
    get_active_display_name:
        unsafe extern "C" fn(device_id: RawStr, context: *mut c_void, write: WriteBytes) -> bool,
    /// display_device::output_state_e
    get_output_state: unsafe extern "C" fn(output: RawStr) -> u8,
    /// {device_id: [numerator, denominator]} of the physical outputs, writes nothing without devices
    get_refresh_rates: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    is_helper_session_available: extern "C" fn() -> bool,
    /// A lease of the pending virtual display's adapter, 0 when it couldn't be resolved
    set_adapter_hint: extern "C" fn() -> u64,
    mark_adapter_hint_ready: extern "C" fn(lease: u64),
    clear_adapter_hint: extern "C" fn(lease: u64),
    /// Opens the virtual display driver unless it's ready; VDISPLAY::DRIVER_STATUS
    ensure_driver: extern "C" fn() -> i32,
    get_shared_guid: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    /// Persists the shared virtual display GUID
    set_shared_guid: unsafe extern "C" fn(guid: RawStr),
    /// VDISPLAY::configuredRenderAdapterMatchesVirtualDisplay
    does_render_adapter_match: unsafe extern "C" fn(guid: *const [u8; 16], context: RawStr) -> bool,
    should_auto_enable_virtual_display: extern "C" fn() -> bool,
    set_client_scale_percent: extern "C" fn(percent: i32),
    set_output_override_lease: unsafe extern "C" fn(output: *const c_char) -> u64,
    clear_output_override_lease: extern "C" fn(lease: u64),
    request_capture_reinit: extern "C" fn(),
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_launch_init wasn't called")
}

fn read_string(read: impl FnOnce(*mut c_void, WriteBytes) -> bool) -> Option<String> {
    let mut bytes = Vec::new();
    read((&raw mut bytes).cast(), write_bytes).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn read_list(read: impl FnOnce(*mut c_void, WriteBytes)) -> Vec<String> {
    unsafe extern "C" fn push(context: *mut c_void, data: *const u8, length: usize) {
        let bytes = unsafe { std::slice::from_raw_parts(data, length) };
        unsafe { &mut *context.cast::<Vec<String>>() }
            .push(String::from_utf8_lossy(bytes).into_owned());
    }
    let mut list = Vec::new();
    read((&raw mut list).cast(), push);
    list
}

fn to_cstring(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// A C++ guard held until dropped
struct Guard(*mut c_void, unsafe extern "C" fn(*mut c_void));

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { (self.1)(self.0) };
        }
    }
}

fn enter_activity() -> Option<Guard> {
    let platform = platform();
    let activity = (platform.enter_activity)();
    (!activity.is_null()).then(|| Guard(activity, platform.leave_activity))
}

fn enter_apply_gate() -> Guard {
    Guard((platform().enter_apply_gate)(), platform().leave_apply_gate)
}

#[cfg(windows)]
fn reserve_cleanup() -> Guard {
    let windows = &platform().windows;
    Guard((windows.reserve_cleanup)(), windows.release_cleanup)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Config {
    sunshine_name: String,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    output_name: String,
    virtual_display_mode: u8,
    virtual_display_layout: u8,
    configuration_option: u8,
    /// 0 automatic, 1 force on, 2 force off
    hdr_request_override: u8,
    #[cfg_attr(not(windows), allow(dead_code))]
    virtual_display_scale_percent: i32,
    config_revert_on_disconnect: bool,
    terminate_on_first_request: bool,
    confirm_app_replacement: bool,
    refresh_multiplier: i32,
    fixed_refresh_millihz: u32,
    vrr_fixed_refresh_millihz: u32,
    rtx_hdr: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    windows_build: Option<u32>,
}

fn get_config() -> Config {
    read_string(|context, write| {
        unsafe { (platform().get_config)(context, write) };
        true
    })
    .and_then(|config| serde_json::from_str(&config).ok())
    .unwrap_or_default()
}

fn get_active_game() -> ActiveGame {
    let mut raw = RawActiveGame::default();
    let client_uuid = read_string(|context, write| {
        unsafe { (platform().get_active_game)(&mut raw, context, write) };
        true
    })
    .unwrap_or_default();
    ActiveGame { raw, client_uuid }
}

fn has_stream_activity() -> bool {
    (platform().has_stream_activity)(true)
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct App {
    id: String,
    uuid: String,
    name: String,
    cmd: String,
    virtual_screen: bool,
    remote_monitor_profile: bool,
    prefer_10bit_sdr: Option<bool>,
    gen1_framegen_fix: bool,
    gen2_framegen_fix: bool,
    frame_generation_enabled: bool,
    lossless_scaling_framegen: bool,
    lossless_scaling_target_fps: Option<i32>,
    lossless_scaling_rtss_limit: Option<i32>,
    frame_generation_provider: String,
    virtual_display_mode: Option<u8>,
    virtual_display_layout: Option<u8>,
    dd_configuration_option: Option<u8>,
    output_name_override: Option<String>,
    config_overrides: Map<String, Value>,
}

fn resolve_app(id: &str, uuid: &str) -> Option<App> {
    read_string(|context, write| unsafe {
        (platform().resolve_app)(id.into(), uuid.into(), context, write)
    })
    .and_then(|app| serde_json::from_str(&app).ok())
}

fn resolve_app_id(id: i32) -> Option<App> {
    (id > 0).then(|| resolve_app(&id.to_string(), "")).flatten()
}

fn merge_overrides(layers: &[&Map<String, Value>]) -> Map<String, Value> {
    let layers = serde_json::to_string(layers).unwrap_or_default();
    read_string(|context, write| {
        unsafe { (platform().merge_overrides)(layers.as_str().into(), context, write) };
        true
    })
    .and_then(|merged| serde_json::from_str(&merged).ok())
    .unwrap_or_default()
}

fn are_overrides_compatible(overrides: &Map<String, Value>) -> bool {
    let overrides = Value::from(overrides.clone()).to_string();
    unsafe { (platform().are_overrides_compatible)(overrides.as_str().into()) }
}

fn get_runtime_overrides() -> Map<String, Value> {
    read_string(|context, write| {
        unsafe { (platform().get_runtime_overrides)(context, write) };
        true
    })
    .and_then(|overrides| serde_json::from_str(&overrides).ok())
    .unwrap_or_default()
}

fn set_runtime_overrides(overrides: &Map<String, Value>) {
    let overrides = Value::from(overrides.clone()).to_string();
    unsafe { (platform().set_runtime_overrides)(overrides.as_str().into()) };
}

fn set_output_override(output: Option<&str>) {
    let output = output.map(to_cstring);
    unsafe {
        (platform().set_output_override)(output.as_ref().map_or(std::ptr::null(), |o| o.as_ptr()))
    };
}

#[cfg_attr(not(windows), allow(dead_code))]
fn get_active_output() -> String {
    read_string(|context, write| {
        unsafe { (platform().get_active_output)(context, write) };
        true
    })
    .unwrap_or_default()
}

fn get_topology_clients(managed: bool) -> Vec<String> {
    read_list(|context, write| unsafe {
        (platform().get_topology_clients)(managed, context, write)
    })
}

fn disconnect_role(client: &str, role: Role, generation: u64) -> bool {
    unsafe { (platform().disconnect_role)(client.into(), role as u8, generation) }
}

fn release_monitor(client: &str, generation: u64, reason: &str) -> bool {
    unsafe { (platform().release_monitor)(client.into(), generation, reason.into()) }
}

fn is_client_enabled(uuid: &str) -> bool {
    !uuid.is_empty()
        && clients::list()
            .iter()
            .any(|client| client.uuid == uuid && client.enabled)
}

/// Captures the host's audio roles before the first display change
#[derive(Default)]
struct AudioHold {
    hold: Option<Arc<audio::Hold>>,
}

impl AudioHold {
    fn capture(&mut self) {
        if self.hold.is_none()
            && cfg!(windows)
            && crate::config::get_setting("audio", "stream")
                .as_bool()
                .unwrap_or(true)
        {
            self.hold = audio::hold_for_display_change().map(Arc::new);
        }
    }

    fn attach(&mut self, pending: &mut Option<Arc<audio::Hold>>) {
        if pending.is_none() {
            pending.clone_from(&self.hold);
        }
        if self.hold.is_none() {
            self.hold.clone_from(pending);
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn capture_and_attach(&mut self, pending: &mut Option<Arc<audio::Hold>>) {
        self.attach(pending);
        self.capture();
        self.attach(pending);
    }
}

fn apply_config(hold: Option<&mut AudioHold>) {
    unsafe extern "C" fn capture(context: *mut c_void) {
        if !context.is_null() {
            unsafe { &mut *context.cast::<AudioHold>() }.capture();
        }
    }
    let context = hold.map_or(std::ptr::null_mut(), |hold| std::ptr::from_mut(hold).cast());
    unsafe { (platform().apply_config)(context, capture) };
}

/// What a pending launch keeps alive until its capture takes it over
#[derive(Default)]
struct Holds {
    audio: Option<Arc<audio::Hold>>,
    #[cfg(target_os = "linux")]
    power: Option<Arc<crate::display_power::Hold>>,
}

/// Recovery's session copies never keep the runtime alive
impl Clone for Holds {
    fn clone(&self) -> Self {
        Holds::default()
    }
}

#[derive(Clone, Default)]
pub struct LaunchSession {
    id: u32,
    role: Role,
    role_generation: u64,
    monitor_profile_uuid: String,
    /// The exact capture target of a Remote Monitor
    remote_capture_output: Option<String>,
    rtsp_source_address: String,
    gcm_key: Vec<u8>,
    iv: [u8; 16],
    av_ping_payload: String,
    control_connect_data: u32,
    host_audio: bool,
    unique_id: String,
    client_uuid: String,
    client_name: String,
    device_name: String,
    hdr_profile: Option<String>,
    width: i32,
    height: i32,
    fps: i32,
    gcmap: i32,
    gcpersist: bool,
    guide_button: (i32, i32),
    playstation_gamepad_mask: i32,
    appid: i32,
    /// The app's virtual_screen, none without an app
    app_virtual_screen: Option<bool>,
    surround_info: i32,
    surround_params: String,
    continuous_audio: bool,
    enable_hdr: bool,
    prefer_sdr_10bit: bool,
    force_sdr: bool,
    enable_sops: bool,
    client_vrr_requested: bool,
    requested_resolution_only: bool,
    hide_cursor: bool,
    efficient_encoding: bool,
    display_scale_percent: i32,
    quiet_idle: bool,
    desk_display: String,
    desk_audio: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    virtual_display_catalog_error: String,
    client_display_mode_override: bool,
    client_display_refresh_millihz: u32,
    exact_requested_refresh_millihz: u32,
    client_requests_virtual_display: bool,
    secondary_game_client: bool,
    client_virtual_display_override: Option<bool>,
    client_display_warning_requested: bool,
    virtual_display: bool,
    normal_vdd_capacity_rejected: bool,
    normal_vdd_identity_newly_reserved: bool,
    normal_vdd_identity_token: u64,
    normal_vdd_owner_uuid: String,
    resolution_override: Option<(i32, i32)>,
    virtual_display_failed: bool,
    virtual_display_mode_override: Option<u8>,
    virtual_display_layout_override: Option<u8>,
    dd_config_option_override: Option<u8>,
    virtual_display_preparation_override: bool,
    output_name_override: Option<String>,
    display_config_preapplied: bool,
    display_config_preapply_attempted: bool,
    virtual_display_guid_bytes: [u8; 16],
    virtual_display_device_id: String,
    virtual_display_ready_since: Option<Instant>,
    virtual_display_hdr_enabled: Option<bool>,
    virtual_display_recreated_on_demand: bool,
    virtual_display_needs_resume_apply: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    virtual_display_topology_snapshot: Option<Vec<Vec<String>>>,
    #[cfg_attr(not(windows), allow(dead_code))]
    pre_virtual_display_refresh_rates: Option<BTreeMap<String, (u32, u32)>>,
    gen1_framegen_fix: bool,
    gen2_framegen_fix: bool,
    frame_generation_enabled: bool,
    lossless_scaling_framegen: bool,
    framegen_refresh_rate: Option<i32>,
    framegen_refresh_millihz: Option<u32>,
    framegen_refresh_multiplier: i32,
    framegen_fixed_refresh: bool,
    frame_generation_provider: String,
    lossless_scaling_target_fps: Option<i32>,
    lossless_scaling_rtss_limit: Option<i32>,
    rtsp_encrypted: bool,
    holds: Holds,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn saturating_refresh_millihz(millihz: u32, multiplier: i32) -> u32 {
    if millihz == 0 || multiplier <= 1 {
        return millihz;
    }
    millihz.saturating_mul(multiplier as u32)
}

fn rounded_fps_from_millihz(millihz: u32) -> i32 {
    ((u64::from(millihz) + 500) / 1000).min(i32::MAX as u64) as i32
}

impl LaunchSession {
    fn is_hdr_requested(&self) -> bool {
        self.enable_hdr && !self.prefer_sdr_10bit && !self.force_sdr
    }

    /// RTX HDR needs an SDR source for an HDR stream
    fn is_hdr_capture_required(&self, config: &Config) -> bool {
        self.is_hdr_requested() && !config.rtx_hdr
    }

    fn get_virtual_display_mode(&self, config: &Config) -> u8 {
        self.virtual_display_mode_override
            .unwrap_or(config.virtual_display_mode)
    }

    fn get_virtual_display_override(&self) -> Option<bool> {
        if let Some(choice) = self.client_virtual_display_override {
            return Some(choice);
        }
        if self.client_requests_virtual_display {
            return Some(true);
        }
        if let Some(output) = &self.output_name_override {
            let output = output.trim_matches([' ', '\t', '\r', '\n']);
            if output.is_empty() {
                return Some(false);
            }
            // Both host drivers share this token; SudoVDA also accepts its legacy alias.
            return Some(is_virtual_display_selection(output, true));
        }
        if self.virtual_display_mode_override == Some(DISABLED) {
            return Some(false);
        }
        if self.virtual_display
            || self.virtual_display_mode_override.is_some()
            || self.virtual_display_layout_override.is_some()
        {
            return Some(true);
        }
        None
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn get_effective_preparation(&self, config: &Config) -> u8 {
        let option = self
            .dd_config_option_override
            .unwrap_or(config.configuration_option);
        if self.virtual_display
            && self.virtual_display_preparation_override
            && option == VERIFY_ONLY
        {
            ENSURE_ACTIVE
        } else {
            option
        }
    }

    /// The virtual display refresh: (rate, millihz, multiplier, fixed)
    #[cfg_attr(not(windows), allow(dead_code))]
    fn get_framegen_refresh(
        &self,
        uses_virtual_display: bool,
        config: &Config,
    ) -> (Option<i32>, Option<u32>, i32, bool) {
        if !uses_virtual_display {
            return (None, None, 1, false);
        }
        let fixed = if self.client_vrr_requested {
            config.vrr_fixed_refresh_millihz
        } else {
            config.fixed_refresh_millihz
        };
        if fixed > 0 {
            return (Some(rounded_fps_from_millihz(fixed)), Some(fixed), 1, true);
        }
        let multiplier = config.refresh_multiplier.max(1);
        if multiplier > 1 && self.fps > 0 {
            let base = if self.client_display_refresh_millihz > 0 {
                self.client_display_refresh_millihz
            } else {
                saturating_refresh_millihz(self.fps as u32, 1000)
            };
            let refresh = saturating_refresh_millihz(base, multiplier);
            if refresh > 0 {
                return (
                    Some(rounded_fps_from_millihz(refresh)),
                    Some(refresh),
                    multiplier,
                    false,
                );
            }
        }
        (None, None, multiplier, false)
    }

    /// The display_request session of this launch
    #[cfg_attr(not(windows), allow(dead_code))]
    fn get_display_json(&self, config: &Config) -> Value {
        let app = resolve_app_id(self.appid);
        json!({
            "width": self.width,
            "height": self.height,
            "fps": self.fps,
            "resolution_override": self.resolution_override,
            "hdr_requested": self.is_hdr_requested(),
            "client_display_mode_override": self.client_display_mode_override,
            "client_display_refresh_millihz": self.client_display_refresh_millihz,
            "framegen_refresh_rate": self.framegen_refresh_rate,
            "framegen_refresh_millihz": self.framegen_refresh_millihz,
            "id": self.id,
            "unique_id": self.unique_id,
            "client_uuid": self.client_uuid,
            "client_name": self.client_name,
            "framegen_refresh_multiplier": self.framegen_refresh_multiplier,
            "framegen_fixed_refresh": self.framegen_fixed_refresh,
            "framegen_fix": self.gen1_framegen_fix || self.gen2_framegen_fix,
            "app_virtual_screen": self.app_virtual_screen == Some(true),
            "virtual_display": self.virtual_display,
            "virtual_display_failed": self.virtual_display_failed,
            "virtual_display_device_id": self.virtual_display_device_id,
            "virtual_display_ready": self.virtual_display_ready_since.is_some(),
            "virtual_display_hdr_enabled": self.virtual_display_hdr_enabled,
            "virtual_display_mode": self.get_virtual_display_mode(config),
            "virtual_display_layout": self.virtual_display_layout_override.unwrap_or(config.virtual_display_layout),
            "preparation": self.dd_config_option_override.unwrap_or(config.configuration_option),
            "virtual_preparation_override": self.virtual_display_preparation_override,
            "output_name_override": self.output_name_override,
            "topology_snapshot": self.virtual_display_topology_snapshot,
            "pre_virtual_display_refresh_rates": self.pre_virtual_display_refresh_rates,
            "output_name": get_active_output(),
            "rtx_hdr": config.rtx_hdr,
            "desktop_session": app.map_or(self.appid <= 0, |app| app.cmd.is_empty()),
            "windows_build": config.windows_build,
            "log_details": false,
        })
    }
}

fn is_virtual_display_selection(output: &str, accept_sudovda_alias: bool) -> bool {
    output.eq_ignore_ascii_case("sunshine:virtual_display")
        || (accept_sudovda_alias && output.eq_ignore_ascii_case("sunshine:sudovda_virtual_display"))
}

/// The launch session as C++ copies it; strings borrow the session
#[repr(C)]
pub struct RawLaunchSession {
    id: u32,
    role: u8,
    role_generation: u64,
    unique_id: RawStr,
    client_uuid: RawStr,
    client_name: RawStr,
    device_name: RawStr,
    monitor_profile_uuid: RawStr,
    /// null data without one
    remote_capture_output: RawStr,
    rtsp_encrypted: bool,
    rtsp_source_address: RawStr,
    gcm_key: RawStr,
    iv: [u8; 16],
    av_ping_payload: RawStr,
    control_connect_data: u32,
    host_audio: bool,
    continuous_audio: bool,
    surround_info: i32,
    surround_params: RawStr,
    width: i32,
    height: i32,
    fps: i32,
    /// 0 without a resolution override
    override_width: i32,
    override_height: i32,
    client_display_mode_override: bool,
    client_display_refresh_millihz: u32,
    gcmap: i32,
    gcpersist: bool,
    guide_button_key: i32,
    guide_button_controller: i32,
    playstation_gamepad_mask: i32,
    enable_hdr: bool,
    prefer_sdr_10bit: bool,
    force_sdr: bool,
    enable_sops: bool,
    client_vrr_requested: bool,
    hide_cursor: bool,
    efficient_encoding: bool,
    quiet_idle: bool,
    desk_display: RawStr,
    desk_audio: bool,
    secondary_game_client: bool,
    virtual_display: bool,
    virtual_display_guid_bytes: [u8; 16],
    normal_vdd_identity_token: u64,
    normal_vdd_owner_uuid: RawStr,
    display_config_preapplied: bool,
    display_config_preapply_attempted: bool,
    gen1_framegen_fix: bool,
    gen2_framegen_fix: bool,
    frame_generation_enabled: bool,
    lossless_scaling_framegen: bool,
    frame_generation_provider: RawStr,
    /// 0 without one
    lossless_scaling_target_fps: i32,
    lossless_scaling_rtss_limit: i32,
    framegen_refresh_rate: i32,
    framegen_refresh_millihz: u32,
    framegen_refresh_multiplier: i32,
    framegen_fixed_refresh: bool,
}

/// A hold the capture keeps, boxed for C++
pub enum Hold {
    Audio(#[allow(dead_code)] Arc<audio::Hold>),
    #[cfg(target_os = "linux")]
    Power(#[allow(dead_code)] Arc<crate::display_power::Hold>),
}

impl LaunchSession {
    fn to_raw(&self) -> RawLaunchSession {
        let positive = |value: Option<i32>| value.filter(|value| *value > 0).unwrap_or(0);
        RawLaunchSession {
            id: self.id,
            role: self.role as u8,
            role_generation: self.role_generation,
            unique_id: self.unique_id.as_str().into(),
            client_uuid: self.client_uuid.as_str().into(),
            client_name: self.client_name.as_str().into(),
            device_name: self.device_name.as_str().into(),
            monitor_profile_uuid: self.monitor_profile_uuid.as_str().into(),
            remote_capture_output: self
                .remote_capture_output
                .as_deref()
                .map_or(RawStr::from(&[][..]), Into::into),
            rtsp_encrypted: self.rtsp_encrypted,
            rtsp_source_address: self.rtsp_source_address.as_str().into(),
            gcm_key: self.gcm_key.as_slice().into(),
            iv: self.iv,
            av_ping_payload: self.av_ping_payload.as_str().into(),
            control_connect_data: self.control_connect_data,
            host_audio: self.host_audio,
            continuous_audio: self.continuous_audio,
            surround_info: self.surround_info,
            surround_params: self.surround_params.as_str().into(),
            width: self.width,
            height: self.height,
            fps: self.fps,
            override_width: self.resolution_override.map_or(0, |(width, _)| width),
            override_height: self.resolution_override.map_or(0, |(_, height)| height),
            client_display_mode_override: self.client_display_mode_override,
            client_display_refresh_millihz: self.client_display_refresh_millihz,
            gcmap: self.gcmap,
            gcpersist: self.gcpersist,
            guide_button_key: self.guide_button.0,
            guide_button_controller: self.guide_button.1,
            playstation_gamepad_mask: self.playstation_gamepad_mask,
            enable_hdr: self.enable_hdr,
            prefer_sdr_10bit: self.prefer_sdr_10bit,
            force_sdr: self.force_sdr,
            enable_sops: self.enable_sops,
            client_vrr_requested: self.client_vrr_requested,
            hide_cursor: self.hide_cursor,
            efficient_encoding: self.efficient_encoding,
            quiet_idle: self.quiet_idle,
            desk_display: self.desk_display.as_str().into(),
            desk_audio: self.desk_audio,
            secondary_game_client: self.secondary_game_client,
            virtual_display: self.virtual_display,
            virtual_display_guid_bytes: self.virtual_display_guid_bytes,
            normal_vdd_identity_token: self.normal_vdd_identity_token,
            normal_vdd_owner_uuid: self.normal_vdd_owner_uuid.as_str().into(),
            display_config_preapplied: self.display_config_preapplied,
            display_config_preapply_attempted: self.display_config_preapply_attempted,
            gen1_framegen_fix: self.gen1_framegen_fix,
            gen2_framegen_fix: self.gen2_framegen_fix,
            frame_generation_enabled: self.frame_generation_enabled,
            lossless_scaling_framegen: self.lossless_scaling_framegen,
            frame_generation_provider: self.frame_generation_provider.as_str().into(),
            lossless_scaling_target_fps: positive(self.lossless_scaling_target_fps),
            lossless_scaling_rtss_limit: positive(self.lossless_scaling_rtss_limit),
            framegen_refresh_rate: self.framegen_refresh_rate.unwrap_or(0),
            framegen_refresh_millihz: self.framegen_refresh_millihz.unwrap_or(0),
            framegen_refresh_multiplier: self.framegen_refresh_multiplier,
            framegen_fixed_refresh: self.framegen_fixed_refresh,
        }
    }
}

/// What the C++ route passes of its request
#[repr(C)]
pub struct RawStreamRequest {
    query: RawStr,
    grant: u64,
    local_address: RawStr,
    remote_address: RawStr,
}

struct Request<'a> {
    args: HashMap<String, String>,
    identity: Option<clients::Client>,
    local_address: &'a str,
    remote_address: &'a str,
}

impl Request<'_> {
    fn get(&self, name: &str) -> Option<&str> {
        self.args
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn get_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.get(name).unwrap_or(default)
    }

    fn get_number(&self, name: &str, default: &str) -> i64 {
        nvhttp::read_digits(self.get_or(name, default).as_bytes())
    }
}

fn trim(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
}

fn parse_virtual_display_mode(value: &str) -> Option<u8> {
    let value = trim(value);
    ["disabled", "per_client", "shared"]
        .iter()
        .position(|mode| mode.eq_ignore_ascii_case(value))
        .map(|mode| mode as u8)
}

fn parse_virtual_display_layout(value: &str) -> Option<u8> {
    let value = trim(value);
    [
        "exclusive",
        "extended",
        "extended_primary",
        "extended_isolated",
        "extended_primary_isolated",
    ]
    .iter()
    .position(|layout| layout.eq_ignore_ascii_case(value))
    .map(|layout| layout as u8)
}

/// Invalid values follow config.cpp's disabled fallback
fn get_preparation_override(overrides: &Map<String, Value>) -> Option<u8> {
    let value = overrides.get("dd_configuration_option")?;
    Some(
        [
            "verify_only",
            "ensure_active",
            "ensure_primary",
            "ensure_only_display",
        ]
        .iter()
        .position(|option| value.as_str() == Some(option))
        .map_or(0, |option| option as u8 + 1),
    )
}

fn to_map(overrides: &BTreeMap<String, String>) -> Map<String, Value> {
    overrides
        .iter()
        .map(|(key, value)| (key.clone(), value.clone().into()))
        .collect()
}

/// Pairs of letters or digits, an odd first one skipped
fn decode_hex(hex: &str) -> Vec<u8> {
    let digits: Vec<u8> = hex
        .bytes()
        .filter(|c| c.is_ascii_digit() || (c | 0x20).is_ascii_lowercase())
        .map(|c| {
            if c.is_ascii_digit() {
                c - b'0'
            } else {
                (c | 0x20).wrapping_sub(b'a').wrapping_add(10)
            }
        })
        .collect();
    digits[digits.len() % 2..]
        .chunks(2)
        .map(|pair| (pair[0] << 4) | pair[1])
        .collect()
}

/// `WxHxR` where R is Hz with up to 3 decimals, or millihertz above 1000
fn parse_display_mode(mode: &str) -> Option<(i32, i32, u32)> {
    let parse = |text: &str, maximum: u32| -> Option<u32> {
        if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        text.parse::<u64>()
            .ok()
            .filter(|value| *value <= u64::from(maximum))
            .map(|value| value as u32)
    };
    let mut parts = mode.split('x');
    let (width, height, refresh) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let width = parse(width, i32::MAX as u32)?;
    let height = parse(height, i32::MAX as u32)?;
    let refresh = match refresh.split_once('.') {
        None => {
            let raw = parse(refresh, 1_000_000)?;
            // Plain 1000 means 1000 Hz, while the larger legacy values (for
            // example 60000) retain their millihertz interpretation.
            if raw > 1000 { raw } else { raw * 1000 }
        }
        Some((whole, fraction)) => {
            if fraction.is_empty() || fraction.len() > 3 {
                return None;
            }
            let scale = [100, 10, 1][fraction.len() - 1];
            parse(whole, 1000)? * 1000 + parse(fraction, 999)? * scale
        }
    };
    (width > 0 && height > 0 && (10_000..=1_000_000).contains(&refresh)).then_some((
        width as i32,
        height as i32,
        refresh,
    ))
}

fn find_client(uuid: &str) -> Option<clients::Client> {
    (!uuid.is_empty())
        .then(|| {
            clients::list()
                .into_iter()
                .find(|client| client.uuid == uuid)
        })
        .flatten()
}

fn resolve_known_client_uuid(launch_id: &str) -> String {
    if launch_id.is_empty() {
        return String::new();
    }
    if find_client(launch_id).is_some() {
        return launch_id.into();
    }
    debug!("Ignoring unmatched launch uniqueid for per-client settings.");
    String::new()
}

fn is_placeholder_client_name(name: &str) -> bool {
    trim(name).eq_ignore_ascii_case("self")
}

/// Only a literal virtualDisplay=0 requests the warning: whether removing it would ask for a
/// virtual display, from the same snapshots the session is built from
fn is_display_warning_requested(
    request: &Request,
    client: Option<&clients::Client>,
    app: Option<&App>,
    config: &Config,
) -> bool {
    if request.get_or("virtualDisplay", "") != "0" {
        return false;
    }
    let (mut mode, mut output, mut client_requests_virtual) = (None, None, false);
    if let Some(client) = client {
        client_requests_virtual = client.always_use_virtual_display;
        if !client.output_name_override.is_empty() {
            output = Some(client.output_name_override.clone());
        }
        mode = parse_virtual_display_mode(&client.virtual_display_mode);
    }
    if let Some(app) = app {
        mode = mode.or(app.virtual_display_mode);
        output = output.or_else(|| app.output_name_override.clone());
    }
    let output_choice = output.map(|output| {
        let output = trim(&output);
        !output.is_empty() && is_virtual_display_selection(output, true)
    });
    // Layout-only and legacy app flags do not consistently request creation on
    // both Launch and Resume. Do not attribute those paths to the wire disable.
    output_choice.unwrap_or(mode.unwrap_or(config.virtual_display_mode) != DISABLED)
        || client_requests_virtual
}

static SESSION_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn make_launch_session(
    host_audio: bool,
    request: &Request,
    identity: &clients::Client,
    use_app_color_preference: bool,
) -> LaunchSession {
    let config = get_config();
    let mut s = LaunchSession {
        id: SESSION_ID
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1),
        role: Role::Game,
        frame_generation_provider: "lossless-scaling".into(),
        framegen_refresh_multiplier: 1,
        device_name: config.sunshine_name.clone(),
        client_uuid: identity.uuid.clone(),
        client_name: identity.name.clone(),
        ..LaunchSession::default()
    };

    // A launch uniqueid is client supplied and cannot authorize a caller. The
    // paired TLS certificate is the only identity used for a session role,
    // per-client settings, or monitor ownership.
    let launch_client_uuid = resolve_known_client_uuid(request.get_or("uniqueid", ""));
    if !launch_client_uuid.is_empty() && launch_client_uuid != s.client_uuid {
        warn!(
            "Ignoring launch uniqueid that conflicts with the authenticated TLS client identity."
        );
    }
    if let Some(name) = request.get("clientName").filter(|name| !name.is_empty()) {
        s.device_name = name.into();
    }
    let original_client_name = trim(&s.client_name).to_owned();
    s.client_name =
        if !original_client_name.is_empty() && is_placeholder_client_name(&original_client_name) {
            warn!("Resolved an unsafe paired-client display name to a host-derived label.");
            [&s.client_name, &s.device_name, &config.sunshine_name]
                .iter()
                .map(|name| trim(name))
                .find(|name| !name.is_empty() && !is_placeholder_client_name(name))
                .unwrap_or("Sunshine")
                .into()
        } else {
            original_client_name
        };

    s.gcm_key = decode_hex(request.get_or("rikey", ""));
    s.host_audio = host_audio;
    let client = find_client(&s.client_uuid);

    if let Some((width, height, refresh)) = parse_display_mode(request.get_or("mode", "0x0x0")) {
        s.exact_requested_refresh_millihz = refresh;
        s.width = width;
        s.height = height;
        s.fps = rounded_fps_from_millihz(refresh);
    }
    if let Some(client) = client
        .as_ref()
        .filter(|client| !client.display_mode.is_empty())
    {
        // The override supplies the physical/virtual display mode, while the
        // client-requested FPS remains the stream cadence. This lets a 120 FPS
        // stream use a precise 59.94 Hz presentation/RTSS limit instead of
        // silently downshifting the encoder to 60 FPS.
        match parse_display_mode(&client.display_mode) {
            Some((width, height, refresh)) => {
                s.width = width;
                s.height = height;
                s.client_display_mode_override = true;
                s.client_display_refresh_millihz = refresh;
            }
            None => warn!("Failed to parse the paired-client display mode override."),
        }
    }
    if let Some(client) = &client {
        s.client_requests_virtual_display = client.always_use_virtual_display;
        s.requested_resolution_only = client.requested_resolution_only;
        if !client.output_name_override.is_empty() {
            s.output_name_override = Some(client.output_name_override.clone());
        }
        s.virtual_display_mode_override = parse_virtual_display_mode(&client.virtual_display_mode);
        s.virtual_display_layout_override =
            parse_virtual_display_layout(&client.virtual_display_layout);
        if !client.hdr_profile.is_empty() {
            s.hdr_profile = Some(client.hdr_profile.clone());
        }
    }
    if request.get("virtualDisplay").is_some() {
        let choice = request.get_number("virtualDisplay", "0") != 0;
        s.client_virtual_display_override = Some(choice);
        if !choice {
            s.virtual_display_mode_override = Some(DISABLED);
        }
    }
    let client_virtual_display_override = s.get_virtual_display_override();

    let scale_factor = request.get_number("scaleFactor", "100");
    if scale_factor > 0 && scale_factor != 100 && s.width > 0 && s.height > 0 {
        let scale = |dimension: i32| {
            let scaled = ((dimension as u64).checked_mul(scale_factor as u64)? / 100) & !1;
            (scaled != 0 && scaled <= i32::MAX as u64).then_some(scaled as i32)
        };
        match (scale(s.width), scale(s.height)) {
            (Some(width), Some(height)) => {
                s.resolution_override = Some((width, height));
                info!("Applied launch resolution override.");
            }
            _ => warn!("Ignoring an invalid client launch resolution override."),
        }
    }

    s.unique_id = request.get_or("uniqueid", "unknown").into();
    let appid_arg = request.get_or("appid", "0");
    let appuuid_arg = request.get_or("appuuid", "");
    let current_app_id = (platform().get_current_app_id)();
    let control = identify_control(
        nvhttp::read_digits(appid_arg.as_bytes()) as i32,
        appuuid_arg,
        current_app_id,
    );
    let launch_app = (control == Control::None)
        .then(|| resolve_app(appid_arg, appuuid_arg))
        .flatten();
    s.client_display_warning_requested =
        is_display_warning_requested(request, client.as_ref(), launch_app.as_ref(), &config);
    s.appid = nvhttp::read_digits(
        launch_app
            .as_ref()
            .map_or(appid_arg, |app| &app.id)
            .as_bytes(),
    ) as i32;
    if (launch_app.is_some() || (control == Control::None && s.appid > 0))
        && let Some(app) = launch_app.clone().or_else(|| resolve_app_id(s.appid))
    {
        s.appid = nvhttp::read_digits(app.id.as_bytes()) as i32;
        s.gen1_framegen_fix = app.gen1_framegen_fix;
        s.gen2_framegen_fix = app.gen2_framegen_fix;
        s.frame_generation_enabled = app.frame_generation_enabled;
        s.lossless_scaling_framegen = app.lossless_scaling_framegen;
        s.lossless_scaling_target_fps = app.lossless_scaling_target_fps;
        s.lossless_scaling_rtss_limit = app.lossless_scaling_rtss_limit;
        s.frame_generation_provider
            .clone_from(&app.frame_generation_provider);
        s.client_display_warning_requested =
            is_display_warning_requested(request, client.as_ref(), Some(&app), &config);
        s.app_virtual_screen = Some(app.virtual_screen);
        s.virtual_display = app.virtual_screen;
        s.virtual_display_mode_override =
            s.virtual_display_mode_override.or(app.virtual_display_mode);
        s.virtual_display_layout_override = s
            .virtual_display_layout_override
            .or(app.virtual_display_layout);
        if s.dd_config_option_override.is_none() {
            s.dd_config_option_override = app
                .dd_configuration_option
                .or_else(|| get_preparation_override(&app.config_overrides));
        }
        if s.output_name_override.is_none() {
            s.output_name_override.clone_from(&app.output_name_override);
        }
    }

    // Resolve display preparation after client and application fields: Client -> Application
    // -> Global. An application's explicit virtual choice also lifts its own VerifyOnly; a
    // client preparation still takes precedence over an application choice.
    let client_preparation = client
        .as_ref()
        .and_then(|client| get_preparation_override(&to_map(&client.config_overrides)));
    let explicit_preparation = client_preparation.or(s.dd_config_option_override);
    let preparation_level = if client_preparation.is_some() {
        2
    } else if s.dd_config_option_override.is_some() {
        1
    } else {
        0
    };
    let client_virtual = client_virtual_display_override.unwrap_or(false);
    let session_virtual = client_virtual_display_override
        .unwrap_or_else(|| s.get_virtual_display_override().unwrap_or(false));
    let virtual_level = if client_virtual {
        2
    } else if session_virtual {
        1
    } else {
        0
    };
    let virtual_choice_wins =
        virtual_level > preparation_level || (virtual_level == 1 && preparation_level == 1);
    s.dd_config_option_override = explicit_preparation;
    s.virtual_display_preparation_override =
        explicit_preparation.unwrap_or(config.configuration_option) == VERIFY_ONLY
            && virtual_choice_wins;

    s.enable_sops = request.get_number("sops", "0") != 0;
    s.surround_info = request.get_number("surroundAudioInfo", "196610") as i32;
    s.surround_params = request.get_or("surroundParams", "").into();
    s.continuous_audio = request.get_number("continuousAudio", "0") != 0;
    s.gcmap = request.get_number("gcmap", "0") as i32;
    s.gcpersist = request.get_number("gcpersist", "0") != 0;
    let playstation_gamepad_mask = request.get_number("psmap", "0") as i32;
    s.playstation_gamepad_mask = if playstation_gamepad_mask > 0 {
        playstation_gamepad_mask & s.gcmap & 0xFFFF
    } else {
        0
    };
    s.enable_hdr = request.get_number("hdrMode", "0") != 0;
    s.client_vrr_requested = request.get_number("clientVrrRequested", "0") != 0;
    s.hide_cursor = request.get_or("hideCursor", "0") == "1";
    s.efficient_encoding = request.get_or("efficient", "0") == "1";
    s.quiet_idle = request.get_or("quiet", "0") == "1";
    let display_scale = request.get_number("displayScale", "0");
    if (100..=500).contains(&display_scale) {
        s.display_scale_percent = display_scale as i32;
    }
    // Resume requests usually omit appid. Resolve the running application's
    // preference as well, before display preparation and HDR request overrides.
    let color_app = launch_app.or_else(|| {
        ((s.appid <= 0 && appuuid_arg.is_empty())
            || matches!(control, Control::Resume | Control::RunningGame))
        .then(|| resolve_app_id(current_app_id))
        .flatten()
    });
    // This transport owns its input settings even when another client owns
    // the shared capture/runtime config. Resume requests inherit the running app.
    let app_overrides = Value::from(
        color_app
            .as_ref()
            .map(|app| app.config_overrides.clone())
            .unwrap_or_default(),
    )
    .to_string();
    let client_overrides = Value::from(
        client
            .as_ref()
            .map(|client| to_map(&client.config_overrides))
            .unwrap_or_default(),
    )
    .to_string();
    unsafe {
        (platform().get_guide_button)(
            app_overrides.as_str().into(),
            client_overrides.as_str().into(),
            &mut s.guide_button.0,
            &mut s.guide_button.1,
        )
    };
    s.prefer_sdr_10bit = color_app
        .as_ref()
        .filter(|_| use_app_color_preference)
        .and_then(|app| app.prefer_10bit_sdr)
        .unwrap_or(
            client
                .as_ref()
                .is_some_and(|client| client.prefer_10bit_sdr),
        );
    if cfg!(any(windows, target_os = "linux")) {
        match config.hdr_request_override {
            1 => (s.enable_hdr, s.prefer_sdr_10bit, s.force_sdr) = (true, false, false),
            2 => (s.enable_hdr, s.force_sdr) = (false, true),
            _ => {}
        }
    }

    // Encrypted RTSP is enabled with client reported corever >= 1
    s.rtsp_encrypted = request.get_number("corever", "0") >= 1;
    s.rtsp_source_address = request.remote_address.into();
    s.av_ping_payload = rand::random::<[u8; 8]>()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect();
    s.control_connect_data = rand::random();
    s.iv[..4].copy_from_slice(&(request.get_number("rikeyid", "0") as i32).to_be_bytes());
    s
}

fn identify_control(id: i32, uuid: &str, running_app_id: i32) -> Control {
    let configured = remote_session::get_configured(&crate::apps::get_published());
    remote_session::identify_in(id, uuid, running_app_id, &configured)
}

// Display creation/topology apply is deliberately synchronous and can
// outlive Moonlight's patience for a launch response. Serialize synthetic
// state transitions so a retry cannot make its dispatch decision against
// half-published ownership or race an explicit disconnect.
static REMOTE_TRANSITION: Mutex<()> = Mutex::new(());
// Configured-app process transitions must be serialized independently from
// RTSP admission.
static NORMAL_TRANSITION: Mutex<()> = Mutex::new(());
// Serialize Input owner retirement with the destructive part of its
// completion callback. Never hold this across transport joins or config apply.
static INPUT_CLEANUP: Mutex<()> = Mutex::new(());

/// The Input transport of the generation is gone
pub fn notify_input_lost(client: &str, generation: u64) {
    let Some(_activity) = enter_activity() else {
        return;
    };
    {
        let _cleanup = lock(&INPUT_CLEANUP);
        // Match ownership and complete destructive cleanup before a retry may
        // prepare its replacement. A generation already retired by /launch has
        // no claim on that replacement, even before its pending record exists.
        if !remote_session::forget_owner(client, Role::Input, generation) {
            return;
        }
        // Do not expire other pending launches while holding the cleanup gate:
        // their callbacks reenter here. A paused game still owns its overrides.
        if (platform().has_stream_activity)(false)
            || (platform().get_current_app_id)() > 0
            || !get_topology_clients(true).is_empty()
        {
            return;
        }
        set_runtime_overrides(&Map::new());
    }
    // Config apply can wait for a launch's read gate, so it must not retain
    // the cleanup gate. It reads the current (possibly replaced) overrides.
    apply_config(None);
}
// resume doesn't always get the parameter "localAudioPlayMode", launch stores it here
static HOST_AUDIO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn lock(mutex: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The GameStream reply under construction
#[derive(Default)]
struct Reply(Map<String, Value>);

impl Reply {
    fn put(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.into(), value.into());
    }

    fn status(&mut self, code: u16, message: &str) {
        nvhttp::put_status(&mut self.0, code, Some(message));
    }

    /// Fails a launch with `resume` 0 first
    fn fail(&mut self, code: u16, message: &str) {
        self.put("resume", 0);
        self.status(code, message);
    }

    fn put_session_url(&mut self, request: &Request, encrypted: bool) {
        let address = read_string(|context, write| {
            unsafe { (platform().get_rtsp_address)(request.local_address.into(), context, write) };
            true
        })
        .unwrap_or_default();
        let scheme = if encrypted { "rtspenc://" } else { "rtsp://" };
        self.put("sessionUrl0", format!("{scheme}{address}"));
    }

    fn put_driver_ready(&mut self) {
        #[cfg(windows)]
        let ready = (platform().is_virtual_display_ready)();
        #[cfg(target_os = "linux")]
        let ready = crate::linux_display::get_capabilities().independent_outputs_ready;
        #[cfg(not(any(windows, target_os = "linux")))]
        let ready = false;
        self.put("VirtualDisplayDriverReady", ready);
    }

    /// Answers, restoring the display first when the launch failed after changing it
    fn send(self, http: &mut HttpRequest, revert_display: bool, resume_trace: u64) {
        if self.0.is_empty() {
            error!(
                "Property tree is empty. Probably, control flow got interrupted by an unexpected C++ exception. This is a bug in Sunshine. Moonlight-qt will report Malformed XML (missing root element)."
            );
        }
        if revert_display {
            revert_display_configuration();
        }
        let tree = Map::from_iter([("root".to_owned(), Value::Object(self.0))]);
        nvhttp::reply(http, &tree, resume_trace);
    }
}

fn revert_display_configuration() {
    #[cfg(windows)]
    crate::dhhost::revert(true, false, false, false, false);
    #[cfg(target_os = "linux")]
    crate::linux_display::revert();
}

/// The capture-adapter-compatible request overrides: app or profile, then the client's
fn get_requested_overrides(
    base: Option<&Map<String, Value>>,
    client: Option<&clients::Client>,
) -> Map<String, Value> {
    let client = client
        .map(|client| to_map(&client.config_overrides))
        .unwrap_or_default();
    let base = base.cloned().unwrap_or_default();
    merge_overrides(&[&base, &client])
}

/// "Auto" client peak brightness follows the selected Windows HDR calibration profile's MHC2
/// peak; an explicit app/client override remains authoritative
fn add_hdr_peak(overrides: &mut Map<String, Value>, client: Option<&clients::Client>) {
    #[cfg(windows)]
    if let Some(client) = client.filter(|client| !client.hdr_profile.is_empty())
        && !overrides.contains_key("rtx_hdr_peak_brightness")
    {
        match crate::vdisplay::get_hdr_profile_peak_nits(&client.hdr_profile) {
            Some(peak) => {
                overrides.insert(
                    "rtx_hdr_peak_brightness".into(),
                    peak.clamp(400, 2000).to_string().into(),
                );
                info!("HDR peak: using the paired client's selected calibration profile.");
            }
            None => warn!(
                "HDR peak: the paired client's selected calibration profile is unreadable; using the configured default."
            ),
        }
    }
    #[cfg(not(windows))]
    let _ = (overrides, client);
}

/// Entry from the C++ route, holding the stream lifecycle gate
pub fn start_stream(
    http: &mut HttpRequest,
    raw: &RawStreamRequest,
    resume: bool,
    current_appid: i32,
    trace_id: u64,
) {
    let query = String::from_utf8_lossy(unsafe { raw.query.as_bytes() });
    let mut args = HashMap::new();
    for (name, value) in crate::http::parse_query(&query) {
        args.entry(name.to_ascii_lowercase())
            .or_insert_with(|| String::from_utf8_lossy(&value).into_owned());
    }
    let local_address = String::from_utf8_lossy(unsafe { raw.local_address.as_bytes() });
    let remote_address = String::from_utf8_lossy(unsafe { raw.remote_address.as_bytes() });
    let mut request = Request {
        args,
        identity: (raw.grant != 0)
            .then(|| clients::resolve(raw.grant))
            .flatten(),
        local_address: &local_address,
        remote_address: &remote_address,
    };
    if resume {
        run_resume(http, &request, current_appid, false, trace_id);
    } else {
        launch(http, &mut request, current_appid, trace_id);
    }
}

/// App-window streaming: a session that captures the client's desk (its private display). It
/// never starts or stops an application, never touches display configuration and never joins
/// the shared desktop producer, so any number of them can run next to each other and next to a
/// normal session.
fn try_launch_window_session(
    reply: &mut Reply,
    request: &Request,
    identity: &clients::Client,
) -> bool {
    if request.get_or("desk", "0") != "1" {
        return false;
    }
    reply.put("resume", 0);
    if !identity.allow_windows || !unsafe { (nvhttp::platform().windows_supported)() } {
        reply.status(403, "App-window streaming is not enabled for this device");
        return true;
    }
    let Some(desk) = crate::desk::call("get_desk", serde_json::json!({ "client": identity.uuid }))
        .filter(|desk| !desk.is_null())
    else {
        reply.status(
            404,
            "Open the desk (POST /actions/desk?op=open) before streaming it",
        );
        return true;
    };
    let display = desk["display"].as_str().unwrap_or_default();
    let mut s = make_launch_session(false, request, identity, false);
    s.desk_display = desk["capture"]
        .as_str()
        .filter(|capture| !capture.is_empty())
        .unwrap_or(display)
        .into();
    s.role = Role::Game;
    s.role_generation = u64::from(s.id);
    s.host_audio = false;
    s.continuous_audio = false;
    s.desk_audio = request.get_or("deskAudio", "0") == "1";
    if !is_client_enabled(&s.client_uuid) {
        reply.status(
            403,
            "Paired client authorization was revoked before stream admission",
        );
        return true;
    }
    if !raise(&s) {
        reply.status(409, "RTSP pending session admission was rejected");
        return true;
    }
    info!(
        "Desk session admitted for client [{}] display {} ({}x{}@{})",
        identity.name, display, s.width, s.height, s.fps
    );
    nvhttp::put_status(&mut reply.0, 200, None);
    reply.put_session_url(request, s.rtsp_encrypted);
    reply.put("gamesession", 1);
    true
}

/// Publishes the session to the pending RTSP admission, which shares its holds
fn raise(s: &LaunchSession) -> bool {
    let to_raw = |hold: Option<Hold>| {
        hold.map_or(std::ptr::null_mut(), |hold| Box::into_raw(Box::new(hold)))
    };
    let audio = to_raw(s.holds.audio.clone().map(Hold::Audio));
    #[cfg(target_os = "linux")]
    let power = to_raw(s.holds.power.clone().map(Hold::Power));
    #[cfg(not(target_os = "linux"))]
    let power = std::ptr::null_mut();
    unsafe { (platform().raise)(&s.to_raw(), audio, power) }
}

fn launch(http: &mut HttpRequest, request: &mut Request, current_appid: i32, trace_id: u64) {
    #[cfg(windows)]
    let _cleanup = reserve_cleanup();
    // Lazy until the authorized normal stream reaches a display boundary.
    // Keep this copy through response/config rollback after metadata unwinds.
    let mut audio = AudioHold::default();
    let mut reply = Reply::default();
    let mut revert_display = false;
    if run_launch(
        http,
        request,
        current_appid,
        trace_id,
        &mut audio,
        &mut reply,
        &mut revert_display,
    ) {
        reply.send(http, revert_display, 0);
    }
}

/// False when it was answered as a resume
fn run_launch(
    http: &mut HttpRequest,
    request: &mut Request,
    current_appid: i32,
    trace_id: u64,
    audio: &mut AudioHold,
    reply: &mut Reply,
    revert_display: &mut bool,
) -> bool {
    if ["rikey", "rikeyid", "localAudioPlayMode"]
        .iter()
        .any(|name| request.get(name).is_none())
        || (request.get("appid").is_none() && request.get("appuuid").is_none())
    {
        reply.fail(400, "Missing a required launch parameter");
        return true;
    }
    let Some(identity) = request.identity.clone() else {
        reply.fail(403, "A paired TLS client identity is required");
        return true;
    };
    if try_launch_window_session(reply, request, &identity) {
        return true;
    }

    let mut appid = request.get_or("appid", "0").to_owned();
    let mut appuuid = request.get_or("appuuid", "").to_owned();
    let configured = remote_session::get_configured(&crate::apps::get_published());
    let cached = remote_session::resolve_tile(
        &identity.uuid,
        nvhttp::read_digits(appid.as_bytes()) as i32,
        &appuuid,
        &configured,
    );
    let cached_running_game = match &cached {
        remote_session::CachedGame::Unavailable => {
            reply.fail(
                404,
                "The application for this cached tile is no longer available",
            );
            return true;
        }
        remote_session::CachedGame::Resolved(app) => {
            let running = current_appid > 0 && app.id == current_appid;
            if !running {
                // The temporary row may outlive the stream it represented. Route the
                // request through normal app admission, including replacement checks and
                // the app's settings in the launch session.
                appid = app.id.to_string();
                appuuid.clone_from(&app.uuid);
                request.args.insert("appid".into(), appid.clone());
                request.args.remove("appuuid");
                if !appuuid.is_empty() {
                    request.args.insert("appuuid".into(), appuuid.clone());
                }
            }
            running
        }
        remote_session::CachedGame::Unknown => false,
    };
    // Synthetic controls are host actions, never configured applications. Do
    // this before resolving the app so a stale/foreign control cannot collide with
    // an apps.json id and launch a real process.
    let mut control = identify_control(
        nvhttp::read_digits(appid.as_bytes()) as i32,
        &appuuid,
        current_appid,
    );
    // Configured profiles are host Monitor actions, never normal process
    // launches. Resolve only an explicit marker on the selected UUID/ID.
    let selected_app = (control == Control::None)
        .then(|| resolve_app(&appid, &appuuid))
        .flatten();
    let selected_monitor_profile = selected_app
        .as_ref()
        .is_some_and(|app| app.remote_monitor_profile);
    if selected_monitor_profile {
        control = Control::Monitor;
    }
    if cached_running_game {
        control = Control::RunningGame;
    }
    // A cached Moonlight tile must not start a removed built-in. Explicit
    // monitor profiles remain independent, as do reconnecting owners.
    let removed_builtin = !selected_monitor_profile && remote_session::is_removed(control);
    // A secondary Moonlight client sees the running game in its projected
    // catalogue even though serverinfo is deliberately presented as free.
    // Launching that advertised entry is therefore a Resume request, not an
    // attempt to start the configured application again.
    if control == Control::None
        && current_appid > 0
        && let Some(active_app) = resolve_app_id(current_appid)
    {
        let requests_active_app = if appuuid.is_empty() {
            nvhttp::read_digits(appid.as_bytes()) == nvhttp::read_digits(active_app.id.as_bytes())
        } else {
            appuuid == active_app.uuid
        };
        if requests_active_app {
            remote_session::clear(&remote_session::APP_REPLACEMENTS, &identity.uuid);
            run_resume(http, request, current_appid, true, trace_id);
            return false;
        }
    }
    if control != Control::None {
        let _remote_transition = lock(&REMOTE_TRANSITION);
        return launch_control(
            http,
            request,
            &identity,
            control,
            removed_builtin,
            selected_monitor_profile.then_some(selected_app).flatten(),
            current_appid,
            trace_id,
            reply,
        );
    }
    launch_app(
        request,
        &identity,
        &appid,
        &appuuid,
        current_appid,
        trace_id,
        audio,
        reply,
        revert_display,
    );
    true
}

#[allow(clippy::too_many_arguments)]
fn launch_control(
    http: &mut HttpRequest,
    request: &Request,
    identity: &clients::Client,
    control: Control,
    removed_builtin: bool,
    monitor_profile: Option<App>,
    current_appid: i32,
    trace_id: u64,
    reply: &mut Reply,
) -> bool {
    let uuid = identity.uuid.as_str();
    let active_game = get_active_game();
    let active_app = resolve_app_id(current_appid);
    let game_generation = active_game.raw.generation;
    let owner = remote_session::get_owner_role(uuid);
    if removed_builtin
        && !((control == Control::Input && owner == Role::Input)
            || (control == Control::Monitor && owner == Role::Monitor))
    {
        reply.put("resume", 0);
        reply.put("gamesession", 0);
        reply.status(404, "This system application has been removed");
        return true;
    }
    let decision = remote_session::dispatch(control, owner, current_appid > 0);
    if !decision.allowed {
        // Authentication and paired-client capabilities were already checked
        // above. A denial here is a state/role conflict, not an authorization
        // failure, so do not show Moonlight a false permission error.
        reply.fail(
            409,
            "Remote session action conflicts with this client's current session state",
        );
        return true;
    }
    remote_session::clear(&remote_session::APP_REPLACEMENTS, uuid);
    if decision.resume && decision.resume_role == Role::Game && current_appid > 0 {
        run_resume(http, request, current_appid, true, trace_id);
        return false;
    }
    let completion = || {
        remote_session::get_completion(control)
            .map_or("".into(), |message| message.to_string_lossy())
    };
    if decision.terminate {
        let caller_owns_active_game =
            !active_game.client_uuid.is_empty() && uuid == active_game.client_uuid;
        let game_app_id = active_app.map_or(0, |app| nvhttp::read_digits(app.id.as_bytes()) as i32);
        // The original game client is not affected by the extra-client safety
        // guard. The setting only opts secondary clients into the one-request path.
        if !get_config().terminate_on_first_request && !caller_owns_active_game {
            if !remote_session::confirm(
                &remote_session::TERMINATIONS,
                uuid,
                game_generation,
                game_app_id,
            ) {
                info!("NVHTTP launch trace #{trace_id} termination confirmation armed.");
                reply.put("resume", 0);
                reply.put("gamesession", 0);
                reply.status(
                    410,
                    "This will close the active stream but leave Remote Monitor and Remote Input connected. Launch Terminate again within 60 seconds to confirm this was intentional.",
                );
                return true;
            }
            info!("NVHTTP launch trace #{trace_id} termination confirmation accepted.");
        } else {
            // Do not let a previous guarded request survive a configuration
            // change or an owner request and confirm a later extra-client launch.
            remote_session::clear(&remote_session::TERMINATIONS, uuid);
            info!("NVHTTP launch trace #{trace_id} first-request termination accepted.");
        }
        let disconnected = (platform().disconnect_game_sessions)();
        (platform().release_terminated_game_displays)();
        // Role-scoped transport teardown deliberately preserves Remote Monitor
        // and Remote Input, but it does not end the configured application.
        (platform().terminate_app)(false);
        reply.put("resume", 0);
        reply.put("gamesession", 0);
        if !disconnected {
            info!(
                "Terminate found no active game transport; closed the paused configured application lifecycle."
            );
        }
        reply.status(410, &completion());
        return true;
    }
    if matches!(
        control,
        Control::DisconnectInput | Control::DisconnectMonitor
    ) {
        if decision.already_complete {
            reply.put("resume", 0);
            reply.put("gamesession", 0);
            reply.status(410, &completion());
            return true;
        }
        let role = if control == Control::DisconnectInput {
            Role::Input
        } else {
            Role::Monitor
        };
        let Some(generation) = remote_session::get_owner_generation(uuid, role) else {
            reply.fail(
                409,
                "Remote session generation is no longer owned by this caller",
            );
            return true;
        };
        disconnect_role(uuid, role, generation);
        // Stop exact-output capture before removing its owned VDD. The join
        // publishes transport loss first; this explicit generation-matched
        // release then removes only the caller's display.
        if role == Role::Monitor && !release_monitor(uuid, generation, "Disconnect Monitor") {
            reply.put("resume", 0);
            reply.put("gamesession", 0);
            reply.status(503, "Remote Monitor display release is retained for retry");
            return true;
        }
        remote_session::forget_owner(uuid, role, generation);
        if cfg!(any(windows, target_os = "linux")) && role == Role::Monitor {
            (platform().cleanup_idle_display)();
        }
        reply.fail(410, &completion());
        reply.put("gamesession", 0);
        return true;
    }
    if matches!(control, Control::Resume | Control::RunningGame) {
        if decision.resume_role == Role::Game && current_appid > 0 {
            run_resume(http, request, current_appid, true, trace_id);
            return false;
        }
        if decision.resume_role != Role::Monitor
            || remote_session::get_owner_generation(uuid, Role::Monitor).is_none()
        {
            reply.fail(
                404,
                "No running game or retained Remote Monitor belongs to this caller",
            );
            return true;
        }
    }
    if !matches!(
        control,
        Control::Input | Control::Monitor | Control::Resume | Control::RunningGame
    ) {
        reply.fail(400, "Unsupported remote session control");
        return true;
    }

    let _normal_transition = lock(&NORMAL_TRANSITION);
    if control == Control::Input {
        // A cached tile or a retry can arrive before the old input transport
        // finishes closing. Retire only this client's previous generation,
        // including pending RTSP startup, before publishing its replacement.
        let generation = {
            // Drain even an expiry callback that already removed the owner. It
            // must finish clearing old overrides before replacement preparation.
            let _cleanup = lock(&INPUT_CLEANUP);
            let generation = remote_session::get_owner_generation(uuid, Role::Input);
            if let Some(generation) = generation {
                remote_session::forget_owner(uuid, Role::Input, generation);
            }
            generation
        };
        if let Some(generation) = generation {
            disconnect_role(uuid, Role::Input, generation);
        }
    }
    let no_active_sessions = !has_stream_activity() && (platform().get_current_app_id)() <= 0;
    let monitor_request = control != Control::Input;
    // Generic Resume resolves the retained profile, including after its app
    // entry has been deleted. A cached different tile cannot replace it.
    let Some(profile) = remote_session::select_profile(
        uuid,
        monitor_profile.as_ref().map_or("", |app| &app.uuid),
        matches!(control, Control::Resume | Control::RunningGame),
        monitor_request,
    ) else {
        reply.fail(
            409,
            "Disconnect Monitor before selecting a different Remote Monitor profile",
        );
        return true;
    };
    if monitor_request && has_monitor_target(&profile) {
        reply.fail(409, "Exact target borrowing is disabled in this build.");
        return true;
    }
    let client = find_client(uuid);
    let requested_overrides =
        get_requested_overrides(profile["config_overrides"].as_object(), client.as_ref());
    if !no_active_sessions && !are_overrides_compatible(&requested_overrides) {
        reply.fail(
            400,
            "Another stream is active with a different capture adapter selection",
        );
        return true;
    }

    let previous_overrides = get_runtime_overrides();
    let mut overrides_applied = false;
    if no_active_sessions {
        let mut overrides = requested_overrides;
        add_hdr_peak(&mut overrides, client.as_ref());
        set_runtime_overrides(&overrides);
        overrides_applied = true;
        apply_config(None);
    }
    let admitted = {
        let _apply_gate = enter_apply_gate();
        if no_active_sessions {
            (platform().record_active_adapter_config)();
        }
        admit_control(request, identity, control, &profile, trace_id, reply)
    };
    if overrides_applied && !admitted {
        set_runtime_overrides(&previous_overrides);
        if !has_stream_activity() {
            apply_config(None);
        } else {
            (platform().mark_deferred_reload)();
        }
    }
    true
}

fn has_monitor_target(profile: &Value) -> bool {
    let Some(target) = profile
        .get("remote-monitor-target")
        .and_then(Value::as_object)
    else {
        return false;
    };
    let field = |name| target.get(name).and_then(Value::as_str);
    let (Some(platform), Some(kind), Some(id)) = (field("platform"), field("kind"), field("id"))
    else {
        return false;
    };
    target.len() == 3
        && matches!(platform, "linux-drm" | "windows-device")
        && matches!(kind, "physical" | "shared-virtual")
        && !id.is_empty()
        && id.len() <= 4096
        && !id.contains(['\r', '\n', '\0'])
}

/// True once admitted
fn admit_control(
    request: &Request,
    identity: &clients::Client,
    control: Control,
    profile: &Value,
    trace_id: u64,
    reply: &mut Reply,
) -> bool {
    let uuid = identity.uuid.as_str();
    let mut s = make_launch_session(false, request, identity, false);
    if s.requested_resolution_only {
        reply.status(
            409,
            "Requested-resolution catalog is supported only for a private Windows game session.",
        );
        return false;
    }
    let config = get_config();
    s.role_generation = u64::from(s.id);
    s.role = if control == Control::Input {
        Role::Input
    } else {
        Role::Monitor
    };
    if control != Control::Input {
        s.monitor_profile_uuid = profile["uuid"].as_str().unwrap_or_default().into();
    }
    s.host_audio = s.role == Role::Monitor;
    s.continuous_audio = false;
    if s.role == Role::Monitor {
        #[cfg(target_os = "linux")]
        {
            s.holds.power = crate::display_power::acquire().map(Arc::new);
            if s.holds.power.is_none() {
                reply.fail(503, "The desktop display could not be woken for streaming");
                return false;
            }
        }
        let mode = format!("{}x{}@{}", s.width, s.height, s.fps);
        // RTX HDR needs an SDR source even though the outgoing stream is HDR.
        let hdr = if cfg!(windows) {
            s.is_hdr_capture_required(&config)
        } else {
            s.is_hdr_requested()
        };
        let mut state = RawMonitorState::default();
        let strings = read_list(|context, write| unsafe {
            (platform().activate_monitor)(
                uuid.into(),
                identity.name.as_str().into(),
                mode.as_str().into(),
                hdr,
                s.role_generation,
                &mut state,
                context,
                write,
            )
        });
        let (output, message) = (
            strings.first().cloned().unwrap_or_default(),
            strings.get(1).cloned().unwrap_or_default(),
        );
        if state.accepted {
            // Publish retryable ownership as well as ready ownership. This makes
            // the reduced Resume/Disconnect Monitor catalogue reachable after a
            // failed apply, and the next Resume retries with a new generation.
            remote_session::remember_owner(uuid, s.role, s.role_generation, Some(profile.clone()));
        }
        if !state.ready || output.is_empty() {
            let message = if message.is_empty() {
                "Remote Monitor exact capture target is not ready"
            } else {
                &message
            };
            reply.fail(if state.retryable { 503 } else { 500 }, message);
            return false;
        }
        s.virtual_display_hdr_enabled = Some(state.hdr_enabled);
        if s.is_hdr_capture_required(&config) && !state.hdr_enabled {
            s.force_sdr = true;
        }
        s.remote_capture_output = Some(output);
        info!("NVHTTP launch trace #{trace_id} Remote Monitor capture target selected.");
    }
    unsafe { (platform().arm_shared_runtime_cleanup)(&s.virtual_display_guid_bytes) };
    let (role, generation) = (s.role, s.role_generation);
    let release = |reason: &str| {
        if role == Role::Monitor {
            if release_monitor(uuid, generation, reason) {
                remote_session::forget_owner(uuid, role, generation);
            }
            if cfg!(any(windows, target_os = "linux")) {
                (platform().cleanup_idle_display)();
            }
        }
    };
    if !is_client_enabled(&s.client_uuid) {
        release("Paired client authorization revoked");
        reply.fail(
            403,
            "Paired client authorization was revoked before stream admission",
        );
        return false;
    }
    if !raise(&s) {
        release("RTSP admission rejected");
        reply.fail(409, "RTSP pending session admission was rejected");
        return false;
    }
    if role != Role::Monitor {
        remote_session::remember_owner(uuid, role, generation, None);
    }
    nvhttp::put_status(&mut reply.0, 200, None);
    reply.put_session_url(request, s.rtsp_encrypted);
    reply.put("gamesession", 1);
    true
}

/// What a failed launch or resume rolls back, in this order
#[derive(Default)]
struct Rollback {
    vulkan_pending: bool,
    /// The normal identity reservation and the aborted virtual display teardown
    display: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    adapter_hint: Option<u64>,
    output_override: bool,
    /// The runtime overrides to restore, none when they stay
    overrides: Option<Map<String, Value>>,
}

impl Rollback {
    /// Everything but the runtime overrides, which wait for the config apply gate to be left.
    /// `action`: Launch or Resume
    fn run(&mut self, s: &LaunchSession, action: &str) {
        #[cfg(windows)]
        if self.vulkan_pending {
            (platform().set_vulkan_hdr_pending)(false);
        }
        if self.display {
            rollback_identity(s);
            teardown_display(s, action);
        }
        #[cfg(windows)]
        if let Some(lease) = self.adapter_hint {
            (platform().windows.clear_adapter_hint)(lease);
        }
        if self.output_override {
            set_output_override(None);
        }
    }

    fn restore_overrides(self, audio: &mut AudioHold) {
        if let Some(overrides) = self.overrides {
            set_runtime_overrides(&overrides);
            if !has_stream_activity() {
                apply_config(Some(audio));
            } else {
                (platform().mark_deferred_reload)();
            }
        }
    }
}

fn rollback_identity(s: &LaunchSession) {
    #[cfg(windows)]
    if s.normal_vdd_identity_newly_reserved {
        unsafe {
            (platform().rollback_identity)(
                s.client_uuid.as_str().into(),
                s.normal_vdd_identity_token,
            )
        };
    }
    #[cfg(target_os = "linux")]
    linux::rollback_identity(s);
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = s;
}

fn teardown_display(s: &LaunchSession, action: &str) {
    #[cfg(windows)]
    {
        let _cleanup = reserve_cleanup();
        if has_stream_activity()
            || !s.virtual_display_catalog_error.is_empty()
            || !s.virtual_display
        {
            return;
        }
        info!("{action} aborted before session start; removing virtual displays.");
        let reason = format!("{}_aborted", action.to_lowercase());
        crate::dhhost::run_cleanup(
            &reason,
            get_config().config_revert_on_disconnect,
            None,
            false,
            false,
        );
    }
    #[cfg(target_os = "linux")]
    if !has_stream_activity() && s.virtual_display {
        if (platform().is_generic_cleanup_allowed)() {
            info!("{action} aborted before session start; restoring Linux private display state.");
            crate::linux_display::revert();
        } else {
            info!(
                "{action} aborted while another managed display identity remains; preserving its composed topology."
            );
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = (s, action);
}

/// Appends the request-time warning after a successful normal admission
fn add_display_warning(reply: &mut Reply, s: &LaunchSession, joining_existing: bool) {
    if !s.client_display_warning_requested
        || joining_existing
        || s.role != Role::Game
        || s.virtual_display
        || s.virtual_display_failed
    {
        return;
    }
    // An existing compositor scene ignores virtual-display requests altogether.
    #[cfg(target_os = "linux")]
    if !crate::linux_display::get_capabilities().independent_outputs {
        return;
    }
    reply.put("clientWarning", "virtual_display_disabled_by_client");
}

/// Prepares the display of a new or joining session; None when it answered the failure
fn prepare_display(
    s: &mut LaunchSession,
    reply: &mut Reply,
    rollback: &mut Rollback,
    audio: &mut AudioHold,
    no_active_sessions: bool,
    allow_display_changes: bool,
    #[cfg(windows)] startup: &mut win::Startup,
    #[cfg(windows)] recovery: Option<&mut Option<win::Recovery>>,
    fail: &dyn Fn(&mut Reply, u16, &str),
) -> Option<()> {
    let config = get_config();
    #[cfg(windows)]
    {
        rollback.display = true;
        win::prepare(
            s,
            audio,
            no_active_sessions,
            allow_display_changes,
            rollback,
            recovery,
            startup,
            &config,
        );
        if !s.virtual_display_catalog_error.is_empty() {
            error!("{}", s.virtual_display_catalog_error);
            fail(reply, 503, &s.virtual_display_catalog_error.clone());
            return None;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = audio;
        let (output, message) =
            linux::prepare(s, no_active_sessions, allow_display_changes, &config);
        if !message.is_empty() {
            fail(reply, 503, &message);
            return None;
        }
        rollback.display = true;
        match linux::reserve_identity(s, &config) {
            linux::Identity::CapacityRejected => {}
            linux::Identity::TopologyFailed => {
                fail(
                    reply,
                    503,
                    "Failed to compose the Linux private streaming displays",
                );
                return None;
            }
            linux::Identity::Ready => {
                if !output.is_empty() {
                    set_output_override(Some(&output));
                    rollback.output_override = true;
                }
            }
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = (
        &rollback,
        audio,
        no_active_sessions,
        allow_display_changes,
        &config,
    );
    if s.normal_vdd_capacity_rejected {
        fail(reply, 409, "Virtual display client limit reached");
        return None;
    }
    Some(())
}

/// Applies the session's display request; None when it answered the failure
fn apply_display(
    s: &mut LaunchSession,
    reply: &mut Reply,
    #[cfg(windows)] startup: &mut win::Startup,
    fail: &dyn Fn(&mut Reply, u16, &str),
    launch: bool,
) -> Option<()> {
    #[cfg(windows)]
    {
        startup.disarm();
        // Display setup is best effort; a locked desktop must remain reachable.
        let applied = win::apply(s, startup);
        if launch {
            s.display_config_preapply_attempted = true;
            s.display_config_preapplied = applied == Some(true);
        }
        match applied {
            None => warn!(
                "Display helper: no display configuration request; using the existing display."
            ),
            Some(false) => warn!(
                "Display helper: display setup did not complete; continuing stream {} with the existing display.",
                if launch { "startup" } else { "resume" }
            ),
            Some(true) => {}
        }
        win::apply_physical_hdr_profile(s);
    }
    #[cfg(not(windows))]
    {
        let _ = launch;
        #[cfg(target_os = "linux")]
        let applied = linux::apply(s, &get_config());
        #[cfg(not(target_os = "linux"))]
        let applied = false;
        if !applied {
            if s.virtual_display {
                let message = "Failed to activate the Linux private streaming display.";
                error!("{message}");
                fail(reply, 503, message);
                return None;
            }
            warn!(
                "Display helper: failed to apply display configuration; continuing with existing display."
            );
        }
    }
    #[cfg(windows)]
    let _ = (reply, fail);
    Some(())
}

/// Probes encoders again before streaming to ensure the chosen encoder matches the active GPU
/// (which could have changed due to hotplugging, driver crash, primary monitor change, or any
/// number of other factors); None when it answered the failure
fn probe_encoders(
    s: &LaunchSession,
    reply: &mut Reply,
    fail: &dyn Fn(&mut Reply, u16, &str),
    action: &str,
) -> Option<()> {
    let platform = platform();
    let failed = if cfg!(windows) && (platform.has_successful_encoder_probe)() {
        debug!("{action} encoder probe skipped (matching selected-GPU cache).");
        false
    } else {
        #[cfg(windows)]
        if !s.virtual_display && !win::has_physical_display() {
            warn!(
                "{action} could not acquire a temporary-display lease; continuing with synthetic encoder validation."
            );
        }
        (platform.probe_encoders)()
    };
    let _ = s;
    if failed {
        let message = "Failed to initialize a video encoder on the selected adapter.";
        error!("{message}");
        fail(reply, 503, message);
        return None;
    }
    Some(())
}

#[allow(clippy::too_many_arguments)]
fn launch_app(
    request: &Request,
    identity: &clients::Client,
    appid_text: &str,
    appuuid: &str,
    current_appid: i32,
    trace_id: u64,
    audio: &mut AudioHold,
    reply: &mut Reply,
    revert_display: &mut bool,
) {
    let uuid = identity.uuid.as_str();
    let _normal_transition = lock(&NORMAL_TRANSITION);
    let requested_app = resolve_app(appid_text, appuuid);
    let appid = nvhttp::read_digits(
        requested_app
            .as_ref()
            .map_or(appid_text, |app| &app.id)
            .as_bytes(),
    );
    if current_appid > 0 {
        if remote_session::has_owners() {
            remote_session::clear(&remote_session::APP_REPLACEMENTS, uuid);
            reply.fail(409, "Remote Input or Remote Monitor is active; launch Terminate before starting a different app");
            return;
        }
        if requested_app.is_none() || appid <= 0 {
            reply.fail(404, "The requested replacement app was not found");
            return;
        }
        if get_config().confirm_app_replacement {
            let generation = get_active_game().raw.generation;
            if !remote_session::confirm(
                &remote_session::APP_REPLACEMENTS,
                uuid,
                generation,
                appid as i32,
            ) {
                info!("NVHTTP launch trace #{trace_id} app replacement confirmation armed.");
                reply.put("resume", 0);
                reply.put("gamesession", 0);
                reply.status(
                    410,
                    "An app is already running. Launch this app again within 60 seconds to confirm that you want to close it.",
                );
                return;
            }
            info!("NVHTTP launch trace #{trace_id} app replacement confirmation accepted.");
        } else {
            remote_session::clear(&remote_session::APP_REPLACEMENTS, uuid);
        }
        info!("NVHTTP launch trace #{trace_id} app replacement requested.");
        (platform().disconnect_game_sessions)();
        (platform().terminate_app)(false);
    }

    let host_audio = request.get_number("localAudioPlayMode", "0") != 0;
    HOST_AUDIO.store(host_audio, std::sync::atomic::Ordering::Relaxed);
    let no_active_sessions = !has_stream_activity();
    let launch_client_uuid = resolve_known_client_uuid(request.get_or("uniqueid", ""));
    if !launch_client_uuid.is_empty() && launch_client_uuid != uuid {
        warn!(
            "Ignoring launch uniqueid for runtime overrides; TLS caller identity is authoritative."
        );
    }
    let client = find_client(uuid);
    // Build the requested layer even when another stream owns the process-wide
    // runtime config. A shared capture may only be joined when its adapter pair
    // is compatible with the one that is already active.
    let requested_overrides = get_requested_overrides(
        requested_app.as_ref().map(|app| &app.config_overrides),
        client.as_ref(),
    );
    // Runtime overrides are global process state. Do not reapply them while
    // another RTSP session is active, otherwise a second client can mutate
    // active stream limits mid-session.
    if !no_active_sessions && !are_overrides_compatible(&requested_overrides) {
        warn!(
            "Rejecting shared launch with a capture adapter selection that differs from the active stream."
        );
        reply.fail(
            400,
            "Another stream is active with a different capture adapter selection",
        );
        return;
    }
    let mut rollback = Rollback::default();
    if no_active_sessions {
        let mut overrides = requested_overrides;
        add_hdr_peak(&mut overrides, client.as_ref());
        set_runtime_overrides(&overrides);
        rollback.overrides = Some(Map::new());
        // Re-apply config so overrides take effect everywhere
        apply_config(Some(audio));
    } else {
        debug!(
            "Launch while an RTSP session is already active; preserving current runtime overrides."
        );
    }

    {
        // Prevent interleaving with hot-apply while we prep/start a session
        let _apply_gate = enter_apply_gate();
        if no_active_sessions {
            (platform().record_active_adapter_config)();
        }
        #[cfg(windows)]
        let mut startup = win::Startup::new();
        // Recover stale restore IPC before any other session display work.
        #[cfg(windows)]
        {
            audio.capture();
            startup.disarm();
        }
        let mut s = make_launch_session(host_audio, request, identity, true);
        admit_app(
            &mut s,
            request,
            appid,
            no_active_sessions,
            audio,
            reply,
            revert_display,
            &mut rollback,
            #[cfg(windows)]
            &mut startup,
        );
        rollback.run(&s, "Launch");
    }
    rollback.restore_overrides(audio);
}

#[allow(clippy::too_many_arguments)]
fn admit_app(
    s: &mut LaunchSession,
    request: &Request,
    appid: i64,
    no_active_sessions: bool,
    audio: &mut AudioHold,
    reply: &mut Reply,
    revert_display: &mut bool,
    rollback: &mut Rollback,
    #[cfg(windows)] startup: &mut win::Startup,
) -> Option<()> {
    let fail = |reply: &mut Reply, code: u16, message: &str| {
        reply.status(code, message);
        reply.put("gamesession", 0);
    };
    if cfg!(not(windows)) && s.requested_resolution_only {
        reply.status(503, "Requested-resolution catalog requires the Windows bundled virtual display producer control 3.8 or later.");
        return None;
    }
    audio.attach(&mut s.holds.audio);
    if no_active_sessions {
        set_output_override(None);
        #[cfg(windows)]
        (platform().windows.cancel_paused_display_cleanup)();
    }
    prepare_display(
        s,
        reply,
        rollback,
        audio,
        no_active_sessions,
        true,
        #[cfg(windows)]
        startup,
        #[cfg(windows)]
        None,
        &fail,
    )?;
    // The display should be restored in case something fails as there are no other sessions.
    if no_active_sessions {
        *revert_display = true;
        apply_display(
            s,
            reply,
            #[cfg(windows)]
            startup,
            &fail,
            true,
        )?;
        probe_encoders(s, reply, &fail, "Launch")?;
    }
    let encryption_mode =
        unsafe { (platform().get_encryption_mode)(request.remote_address.into()) };
    if !s.rtsp_encrypted && encryption_mode == ENCRYPTION_MODE_MANDATORY {
        error!("Rejecting client that cannot comply with mandatory encryption requirement");
        fail(
            reply,
            403,
            "Encryption is mandatory for this host but unsupported by the client",
        );
        return None;
    }
    #[cfg(windows)]
    {
        rollback.vulkan_pending = true;
    }
    if appid > 0 {
        #[cfg(windows)]
        (platform().set_vulkan_hdr_pending)(s.is_hdr_requested());
        if s.lossless_scaling_target_fps.is_none_or(|fps| fps <= 0) && s.fps > 0 {
            s.lossless_scaling_target_fps = Some(s.fps);
        }
        if s.lossless_scaling_rtss_limit.is_none_or(|limit| limit <= 0)
            && let Some(target) = s.lossless_scaling_target_fps.filter(|target| *target > 0)
        {
            let limit = (f64::from(target) * 0.5).round() as i32;
            s.lossless_scaling_rtss_limit = (limit > 0).then_some(limit);
        }
        let error = unsafe { (platform().execute)(appid as i32, &s.to_raw()) };
        if error != 0 {
            fail(
                reply,
                error as u16,
                "Failed to start the specified application",
            );
            return None;
        }
    }
    // From this point forward, the app is considered started and runtime overrides (if any)
    // should remain active until the app terminates.
    rollback.overrides = None;
    nvhttp::put_status(&mut reply.0, 200, None);
    reply.put_session_url(request, s.rtsp_encrypted);
    reply.put("gamesession", 1);
    reply.put_driver_ready();
    unsafe { (platform().arm_shared_runtime_cleanup)(&s.virtual_display_guid_bytes) };
    let admitted = is_client_enabled(&s.client_uuid);
    if !admitted || !raise(s) {
        if appid > 0 {
            (platform().terminate_app)(true);
        }
        if admitted {
            fail(reply, 409, "RTSP pending session admission was rejected");
        } else {
            fail(
                reply,
                403,
                "Paired client authorization was revoked before stream admission",
            );
        }
        return None;
    }
    rollback.vulkan_pending = false;
    rollback.display = false;
    rollback.output_override = false;
    add_display_warning(reply, s, !no_active_sessions);
    // Stream was started successfully, we will revert the config when the app or session terminates
    *revert_display = false;
    Some(())
}

fn run_resume(
    http: &mut HttpRequest,
    request: &Request,
    current_appid: i32,
    launched_from_applist: bool,
    trace_id: u64,
) {
    // The reply can restore through the helper after the virtual-display teardown has completed
    #[cfg(windows)]
    let _cleanup = reserve_cleanup();
    // Lazy until the authorized normal stream reaches a display boundary.
    // Keep this copy through response/config rollback after metadata unwinds.
    let mut audio = AudioHold::default();
    let mut reply = Reply::default();
    let mut revert_display = false;
    resume(
        request,
        current_appid,
        launched_from_applist,
        trace_id,
        &mut audio,
        &mut reply,
        &mut revert_display,
    );
    reply.send(http, revert_display, trace_id);
}

fn resume(
    request: &Request,
    current_appid: i32,
    launched_from_applist: bool,
    trace_id: u64,
    audio: &mut AudioHold,
    reply: &mut Reply,
    revert_display: &mut bool,
) {
    // proc_t::terminate() leaves the app id at -1 and nothing resets it to 0, so any
    // non-positive id means nothing is running. Comparing against 0 alone would let a
    // stale /resume run the whole resume path for an app that no longer exists.
    if current_appid <= 0 {
        reply.fail(503, "No running app to resume");
        return;
    }
    if request.get("rikey").is_none() || request.get("rikeyid").is_none() {
        reply.fail(400, "Missing a required resume parameter");
        return;
    }
    let Some(identity) = request.identity.as_ref() else {
        reply.fail(403, "A paired TLS client identity is required");
        return;
    };
    if try_launch_window_session(reply, request, identity) {
        return;
    }
    let _normal_transition = lock(&NORMAL_TRANSITION);
    let uuid = identity.uuid.as_str();
    // A client runs one normal game stream, so one it still has is a dead transport (e.g. its
    // network path changed) that would otherwise hold the capture until the peer times out.
    // Desk sessions carry a nonzero generation and are kept.
    if disconnect_role(uuid, Role::Game, 0) {
        info!("Resume replaced this client's previous game stream.");
    }
    let no_active_sessions = !has_stream_activity();
    let active_game = get_active_game();
    let secondary_game_client =
        !active_game.client_uuid.is_empty() && active_game.client_uuid != uuid;
    let mut retained_output = None;
    #[cfg(windows)]
    let mut retained_device_id = None;
    let mut retained_output_ready = false;
    if no_active_sessions
        && let Some(retained) = read_string(|context, write| unsafe {
            (platform().get_output_override)(context, write)
        })
        .filter(|output| !output.is_empty())
    {
        let capture_outputs =
            read_list(|context, write| unsafe { (platform().get_capture_outputs)(context, write) });
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut capture_name = retained.clone();
        // Normal virtual outputs retain a device UUID, while capture enumeration publishes GDI
        // names. Resolve only that exact active device; retain the UUID separately for lease
        // authorization.
        #[cfg(windows)]
        if let Some(name) = read_string(|context, write| unsafe {
            (platform().windows.get_active_display_name)(retained.as_str().into(), context, write)
        }) {
            capture_name = name;
            retained_device_id = Some(retained.clone());
        }
        retained_output_ready = capture_outputs.contains(&capture_name);
        if retained_output_ready {
            retained_output = Some(retained);
            info!("Resume will join the capture-ready retained game output.");
        }
    }
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut exclusive_retained_catalog_owner = false;
    // A capture-ready retained output is not a shared capture when the paired
    // app owner still owns this exact normal Sunshine display and every live,
    // pending, starting and tearing-down transport has released capture.
    #[cfg(windows)]
    if no_active_sessions
        && retained_output.is_some()
        && let Some(device_id) = &retained_device_id
        && active_game.raw.has_active_app
        && active_game.raw.normal_vdd_identity_token != 0
        && !active_game.client_uuid.is_empty()
        && active_game.client_uuid == uuid
    {
        exclusive_retained_catalog_owner = crate::sunshine_vd::does_cleanup_target_match(
            win::to_guid(win::get_stable_guid(&active_game.client_uuid)),
            device_id,
        ) && win::supports_catalog();
    }
    let joining_existing_output = secondary_game_client
        || !no_active_sessions
        || (retained_output_ready && !exclusive_retained_catalog_owner);

    let resume_client_uuid = resolve_known_client_uuid(request.get_or("uniqueid", ""));
    if !resume_client_uuid.is_empty() && resume_client_uuid != uuid {
        warn!(
            "Ignoring resume uniqueid for runtime overrides; TLS caller identity is authoritative."
        );
    }
    let running_app = resolve_app_id(current_appid);
    let requested_overrides = get_requested_overrides(
        running_app.as_ref().map(|app| &app.config_overrides),
        find_client(uuid).as_ref(),
    );
    if !no_active_sessions && !are_overrides_compatible(&requested_overrides) {
        warn!(
            "Rejecting shared resume with a capture adapter selection that differs from the active stream."
        );
        reply.fail(
            400,
            "Another stream is active with a different capture adapter selection",
        );
        return;
    }
    let mut rollback = Rollback::default();
    if no_active_sessions && !secondary_game_client {
        let previous = get_runtime_overrides();
        set_runtime_overrides(&requested_overrides);
        apply_config(Some(audio));
        rollback.overrides = Some(previous);
    }
    let allow_session_display_changes =
        get_config().config_revert_on_disconnect && !joining_existing_output;
    if no_active_sessions && allow_session_display_changes && !exclusive_retained_catalog_owner {
        set_output_override(None);
    }
    if no_active_sessions && request.get("localAudioPlayMode").is_some() {
        HOST_AUDIO.store(
            request.get_number("localAudioPlayMode", "0") != 0,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    #[cfg(windows)]
    if no_active_sessions {
        (platform().windows.cancel_paused_display_cleanup)();
    }
    {
        // Prevent interleaving with hot-apply while we prep/resume a session
        let _apply_gate = enter_apply_gate();
        if no_active_sessions {
            (platform().record_active_adapter_config)();
        }
        #[cfg(windows)]
        let mut startup = win::Startup::new();
        // The admission path also uses this attempt for on-demand recreation.
        #[cfg(windows)]
        if allow_session_display_changes {
            audio.capture();
            startup.disarm();
        }
        let host_audio = HOST_AUDIO.load(std::sync::atomic::Ordering::Relaxed);
        let mut s = make_launch_session(host_audio, request, identity, true);
        let joined = Joined {
            no_active_sessions,
            allow_session_display_changes,
            joining_existing_output,
            secondary_game_client,
            exclusive_retained_catalog_owner,
            retained_output,
            retained_output_ready,
            active_game,
        };
        admit_resume(
            &mut s,
            request,
            &joined,
            launched_from_applist,
            trace_id,
            audio,
            reply,
            revert_display,
            &mut rollback,
            #[cfg(windows)]
            &mut startup,
        );
        rollback.run(&s, "Resume");
    }
    rollback.restore_overrides(audio);
}

/// What resume found of the running game
struct Joined {
    no_active_sessions: bool,
    allow_session_display_changes: bool,
    joining_existing_output: bool,
    secondary_game_client: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    exclusive_retained_catalog_owner: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    retained_output: Option<String>,
    #[cfg_attr(not(windows), allow(dead_code))]
    retained_output_ready: bool,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    active_game: ActiveGame,
}

#[allow(clippy::too_many_arguments)]
fn admit_resume(
    s: &mut LaunchSession,
    request: &Request,
    joined: &Joined,
    launched_from_applist: bool,
    trace_id: u64,
    audio: &mut AudioHold,
    reply: &mut Reply,
    revert_display: &mut bool,
    rollback: &mut Rollback,
    #[cfg(windows)] startup: &mut win::Startup,
) -> Option<()> {
    let fail = |reply: &mut Reply, code: u16, message: &str| reply.fail(code, message);
    if cfg!(not(windows)) && s.requested_resolution_only {
        reply.status(503, "Requested-resolution catalog requires the Windows bundled virtual display producer control 3.8 or later.");
        return None;
    }
    audio.attach(&mut s.holds.audio);
    s.secondary_game_client = joined.secondary_game_client;
    let active_game = &joined.active_game;
    #[cfg(windows)]
    let retained_owner_eligible = joined.no_active_sessions
        && !joined.secondary_game_client
        && active_game.raw.has_active_app
        && active_game.raw.normal_vdd_identity_token != 0
        && !active_game.client_uuid.is_empty();
    #[cfg(windows)]
    let mut recovery = None;
    #[cfg(windows)]
    if !joined.exclusive_retained_catalog_owner
        && retained_owner_eligible
        && joined.retained_output_ready
        && let Some(retained_output) = &joined.retained_output
    {
        let guid = win::get_stable_guid(&active_game.client_uuid);
        let resolved = win::resolve_stable_device_id(
            &active_game.client_uuid,
            retained_output,
            &s.client_name,
        );
        if resolved.is_some_and(|device| device.eq_ignore_ascii_case(retained_output))
            && win::does_render_adapter_match(guid, "retained RTSP game output recovery rearm")
        {
            win::stage_recovery(
                &mut recovery,
                s,
                &active_game.client_uuid,
                guid,
                retained_output,
                &get_config(),
            );
        } else {
            warn!(
                "Retained game output is capture-ready but does not resolve to the running app's normal virtual-display identity; recovery will remain idle."
            );
        }
    }
    // The application retains its normal display lease while paused. A new
    // TLS client resuming it must not create a second normal-game identity.
    #[cfg(target_os = "linux")]
    {
        let owner = get_active_game();
        s.normal_vdd_owner_uuid =
            if owner.raw.normal_vdd_identity_token != 0 && !owner.client_uuid.is_empty() {
                owner.client_uuid
            } else {
                s.client_uuid.clone()
            };
    }
    if joined.joining_existing_output {
        // A secondary game transport attaches to the display already owned by
        // the running app. Its per-client virtual-display preferences must not
        // create, reclaim, or retarget a display while another transport owns
        // the active capture source.
        s.virtual_display = false;
        s.client_requests_virtual_display = false;
        s.client_virtual_display_override = None;
        s.virtual_display_mode_override = Some(DISABLED);
        s.virtual_display_layout_override = None;
        s.dd_config_option_override = None;
        s.virtual_display_preparation_override = false;
        s.output_name_override = None;
        s.virtual_display_guid_bytes = [0; 16];
        s.virtual_display_device_id.clear();
        info!(
            "Joining the running game's active capture output without preparing a per-client display."
        );
    }
    #[cfg(windows)]
    {
        if joined.joining_existing_output
            && (s.requested_resolution_only || !win::allows_shared_catalog_capture())
        {
            rollback.display = true;
            reply.fail(
                409,
                "Requested-resolution catalog is private, or the existing capture catalog could not be verified; this client cannot share it.",
            );
            return None;
        }
        if joined.joining_existing_output {
            rollback.display = true;
        } else {
            prepare_display(
                s,
                reply,
                rollback,
                audio,
                joined.no_active_sessions,
                joined.allow_session_display_changes,
                startup,
                retained_owner_eligible.then_some(&mut recovery),
                &fail,
            )?;
        }
    }
    #[cfg(not(windows))]
    prepare_display(
        s,
        reply,
        rollback,
        audio,
        joined.no_active_sessions,
        joined.allow_session_display_changes,
        &fail,
    )?;

    if joined.no_active_sessions {
        // Prepare the display only without active sessions, before probing encoders as it could
        // change the active displays. Physical displays keep the apply gate; ready Linux private
        // outputs need no modeset on resume.
        let should_apply = if cfg!(target_os = "linux") && s.virtual_display {
            s.normal_vdd_identity_newly_reserved
                || s.virtual_display_recreated_on_demand
                || s.virtual_display_needs_resume_apply
        } else {
            joined.allow_session_display_changes
                || (cfg!(not(target_os = "linux"))
                    && (s.virtual_display_recreated_on_demand
                        || s.virtual_display_needs_resume_apply))
        };
        if should_apply {
            debug!("NVHTTP Resume trace #{trace_id} applying session display request.");
            *revert_display = joined.allow_session_display_changes || s.virtual_display_failed;
            apply_display(
                s,
                reply,
                #[cfg(windows)]
                startup,
                &fail,
                false,
            )?;
        } else {
            debug!("Display helper: skipping resume apply; only deferrals are allowed.");
        }
        probe_encoders(s, reply, &fail, "Resume")?;
    }
    let encryption_mode =
        unsafe { (platform().get_encryption_mode)(request.remote_address.into()) };
    if !s.rtsp_encrypted && encryption_mode == ENCRYPTION_MODE_MANDATORY {
        error!("Rejecting client that cannot comply with mandatory encryption requirement");
        reply.status(
            403,
            "Encryption is mandatory for this host but unsupported by the client",
        );
        reply.put("gamesession", 0);
        return None;
    }
    nvhttp::put_status(&mut reply.0, 200, None);
    reply.put_session_url(request, s.rtsp_encrypted);
    reply.put(
        if launched_from_applist {
            "gamesession"
        } else {
            "resume"
        },
        1,
    );
    reply.put_driver_ready();
    unsafe { (platform().arm_shared_runtime_cleanup)(&s.virtual_display_guid_bytes) };
    if !is_client_enabled(&s.client_uuid) {
        reply.fail(
            403,
            "Paired client authorization was revoked before stream admission",
        );
        return None;
    }
    if !raise(s) {
        reply.fail(409, "RTSP pending session admission was rejected");
        return None;
    }
    // The handler owns the stream lifecycle gate from before the old capture
    // finishes through pending RTSP publication and this recovery handoff.
    // An idle finalizer therefore cannot cancel the replacement worker in
    // between admission and publication.
    #[cfg(windows)]
    if let Some(recovery) = recovery {
        win::schedule_recovery(recovery);
        info!("Rearmed retained normal virtual-display recovery after RTSP Resume admission.");
    }
    rollback.display = false;
    rollback.output_override = false;
    rollback.overrides = None;
    add_display_warning(reply, s, joined.joining_existing_output);
    *revert_display = false;
    let _ = active_game;
    Some(())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::linux_display::{self, Session};

    pub enum Identity {
        Ready,
        CapacityRejected,
        TopologyFailed,
    }

    /// Runs `f` on the session as the Linux displays see it, then takes back what they changed
    fn with_session<R>(
        s: &mut LaunchSession,
        config: &Config,
        f: impl FnOnce(&mut Session) -> (R, String),
    ) -> R {
        let strings = [
            &s.client_name,
            &s.client_uuid,
            &s.normal_vdd_owner_uuid,
            &s.unique_id,
            s.output_name_override
                .as_ref()
                .unwrap_or(&config.output_name),
            &s.virtual_display_device_id,
        ]
        .map(|text| to_cstring(text));
        let output_name_override = s.output_name_override.as_deref().map(to_cstring);
        let mut raw = Session {
            id: s.id,
            client_name: strings[0].as_ptr(),
            client_uuid: strings[1].as_ptr(),
            owner_uuid: strings[2].as_ptr(),
            unique_id: strings[3].as_ptr(),
            mode: s.get_virtual_display_mode(config),
            layout: s
                .virtual_display_layout_override
                .unwrap_or(config.virtual_display_layout),
            client_virtual_override: s.client_virtual_display_override.map_or(-1, i8::from),
            client_requests_virtual: s.client_requests_virtual_display,
            output_name_override: output_name_override
                .as_ref()
                .map_or(std::ptr::null(), |output| output.as_ptr()),
            requested_output: strings[4].as_ptr(),
            hdr_requested: s.is_hdr_requested(),
            hdr_capture_required: s.is_hdr_capture_required(config),
            width: s.width,
            height: s.height,
            fps: s.fps,
            override_width: s.resolution_override.map_or(0, |(width, _)| width),
            override_height: s.resolution_override.map_or(0, |(_, height)| height),
            client_display_mode_override: s.client_display_mode_override,
            client_display_refresh_millihz: s.client_display_refresh_millihz,
            framegen_refresh_rate: s.framegen_refresh_rate.unwrap_or(0),
            framegen_refresh_millihz: s.framegen_refresh_millihz.unwrap_or(0),
            preparation: s.get_effective_preparation(config),
            rtx_hdr: config.rtx_hdr,
            virtual_display: s.virtual_display,
            virtual_display_failed: s.virtual_display_failed,
            recreated_on_demand: s.virtual_display_recreated_on_demand,
            needs_resume_apply: s.virtual_display_needs_resume_apply,
            force_sdr: s.force_sdr,
            device_id: strings[5].as_ptr(),
            hdr_enabled: s.virtual_display_hdr_enabled.map_or(-1, i8::from),
            ready_since: 0,
            has_power_guard: s.holds.power.is_some(),
            power_guard: std::ptr::null_mut(),
            disable_mode_override: false,
            set_output_override: false,
        };
        let (result, output_name) = f(&mut raw);
        s.virtual_display = raw.virtual_display;
        s.virtual_display_failed = raw.virtual_display_failed;
        s.virtual_display_recreated_on_demand = raw.recreated_on_demand;
        s.virtual_display_needs_resume_apply = raw.needs_resume_apply;
        s.force_sdr = raw.force_sdr;
        if raw.device_id.is_null() {
            s.virtual_display_device_id = if raw.virtual_display {
                output_name.clone()
            } else {
                String::new()
            };
        }
        s.virtual_display_hdr_enabled = (raw.hdr_enabled >= 0).then_some(raw.hdr_enabled != 0);
        match raw.ready_since {
            1 => s.virtual_display_ready_since = None,
            2 => s.virtual_display_ready_since = Some(Instant::now()),
            _ => {}
        }
        if !raw.power_guard.is_null() {
            let hold =
                unsafe { Box::from_raw(raw.power_guard.cast::<crate::display_power::Hold>()) };
            s.holds.power = Some(Arc::new(*hold));
        }
        if raw.disable_mode_override {
            s.virtual_display_mode_override = Some(DISABLED);
        }
        if raw.set_output_override {
            s.output_name_override = Some(output_name);
        }
        result
    }

    /// Resolves the virtual display policy and reserves an exact private output: (output, error)
    pub fn prepare(
        s: &mut LaunchSession,
        no_active_sessions: bool,
        allow_display_changes: bool,
        config: &Config,
    ) -> (String, String) {
        with_session(s, config, |raw| {
            let prepared =
                linux_display::prepare_session(raw, no_active_sessions, allow_display_changes);
            ((prepared.output.clone(), prepared.error), prepared.output)
        })
    }

    /// Applies and verifies synchronously, then publishes the verified HDR and readiness state
    pub fn apply(s: &mut LaunchSession, config: &Config) -> bool {
        with_session(s, config, |raw| {
            (linux_display::apply_session(raw), String::new())
        })
    }

    fn get_owner(s: &LaunchSession) -> &str {
        if s.normal_vdd_owner_uuid.is_empty() {
            &s.client_uuid
        } else {
            &s.normal_vdd_owner_uuid
        }
    }

    fn retire(owner: &str, token: u64, check_protected: bool) {
        let can_retire = unsafe { (platform().rollback_identity)(owner.into(), token) };
        let protected = check_protected
            && get_topology_clients(false)
                .iter()
                .any(|client| client == owner);
        if can_retire && (platform().reapply_topology)() && !protected {
            linux_display::remove_remote(owner);
        }
    }

    pub fn reserve_identity(s: &mut LaunchSession, config: &Config) -> Identity {
        if !s.virtual_display
            || s.get_virtual_display_mode(config) == SHARED
            || s.role != Role::Game
            || s.normal_vdd_identity_token != 0
        {
            return Identity::Ready;
        }
        let owner = get_owner(s).to_owned();
        let mut reservation = RawReservation::default();
        unsafe {
            (platform().reserve_identity)(
                owner.as_str().into(),
                s.client_name.as_str().into(),
                s.width,
                s.height,
                s.fps,
                s.is_hdr_requested(),
                &mut reservation,
            )
        };
        if !reservation.accepted {
            // The prepared connector is already leased. No coordinator token
            // exists for the usual rollback to retire this rejected owner.
            if !linux_display::remove_remote(&owner) {
                error!(
                    "Linux private display: failed to release the capacity-rejected client output."
                );
            }
            s.normal_vdd_capacity_rejected = true;
            s.virtual_display_failed = true;
            return Identity::CapacityRejected;
        }
        s.normal_vdd_identity_token = reservation.token;
        s.normal_vdd_identity_newly_reserved = reservation.newly_reserved;
        // Only a new normal-game identity or output is recomposed: replaying a retained topology can
        // transiently modeset a fullscreen game to the raw client mode before its remapped mode applies
        let reapply = reservation.newly_reserved || s.virtual_display_needs_resume_apply;
        if reapply {
            let stream_active = has_stream_activity();
            (platform().refresh_monitor_baseline)(stream_active);
            if !stream_active
                && get_topology_clients(true) == [owner.clone()]
                && get_topology_clients(false).is_empty()
            {
                // Launch/resume applies and verifies the parsed session configuration
                // before admitting the stream. Composing its raw client mode first
                // doubles KScreen/HDR setup and may immediately undo mode overrides.
                s.virtual_display_needs_resume_apply = true;
                debug!(
                    "Linux private display: deferring the sole game output to the verified session apply."
                );
                return Identity::Ready;
            }
        } else {
            debug!(
                "Linux private display: reusing the retained game topology without a resume modeset."
            );
        }
        // Some(whether a protected Remote Monitor keeps its output)
        let failed = if reapply && !(platform().reapply_topology)() {
            Some(true)
        } else if !with_session(s, config, |raw| {
            (linux_display::publish_session_state(raw), String::new())
        }) {
            error!(
                "Linux private display: composed output did not publish verified session state."
            );
            Some(false)
        } else {
            None
        };
        if let Some(check_protected) = failed {
            if reservation.newly_reserved {
                retire(&owner, reservation.token, check_protected);
            }
            s.normal_vdd_identity_token = 0;
            s.normal_vdd_identity_newly_reserved = false;
            s.virtual_display_failed = true;
            return Identity::TopologyFailed;
        }
        Identity::Ready
    }

    pub fn rollback_identity(s: &LaunchSession) {
        if s.normal_vdd_identity_newly_reserved {
            retire(get_owner(s), s.normal_vdd_identity_token, true);
        }
    }
}

#[cfg(windows)]
mod win {
    use std::time::Duration;

    use windows::core::GUID;

    use super::*;
    use crate::vdbackend::{self, Created, Driver};
    use crate::{dhclient, dhhost, display_request, sudovda, sunshine_vd, vdisplay};

    const PER_CLIENT: u8 = 1;
    const STATUS_OK: i32 = 0;

    fn windows() -> &'static WindowsPlatform {
        &platform().windows
    }

    /// The display work of one stream start shares the APPLY verification budget, so capture can
    /// begin before the client's first-video timeout
    pub struct Startup {
        deadline: Instant,
        disarmed: bool,
    }

    impl Startup {
        pub fn new() -> Self {
            Startup {
                deadline: Instant::now() + Duration::from_secs(8),
                disarmed: false,
            }
        }

        fn is_cancelled(&self) -> bool {
            dhclient::is_shutdown_requested() || Instant::now() >= self.deadline
        }

        /// Preflight, VDD admission and pre-APPLY share one attempt. A failed preflight must
        /// neither fall through to legacy helper termination nor gain a fresh reconnect budget at
        /// the next display boundary.
        pub fn disarm(&mut self) {
            if !std::mem::replace(&mut self.disarmed, true) {
                dhhost::disarm(Some(&|| self.is_cancelled()), Some(self.deadline), true);
            }
        }
    }

    pub fn to_guid(bytes: [u8; 16]) -> GUID {
        unsafe { std::mem::transmute(bytes) }
    }

    /// The canonical text, its first three fields in Windows memory order
    fn parse_uuid(text: &str) -> Option<[u8; 16]> {
        (text.len() == 36)
            .then(|| uuid::Uuid::parse_str(text).ok())
            .flatten()
            .map(|uuid| uuid.to_bytes_le())
    }

    /// The bytes in memory order
    fn format_uuid(bytes: [u8; 16]) -> String {
        format!("{:X}", uuid::Uuid::from_bytes(bytes).hyphenated())
    }

    pub fn get_stable_guid(stable_id: &str) -> [u8; 16] {
        if let Some(uuid) = (!stable_id.is_empty())
            .then(|| parse_uuid(stable_id))
            .flatten()
        {
            return uuid;
        }
        let hash = |domain: &str| {
            domain
                .bytes()
                .chain(stable_id.bytes())
                .fold(14695981039346656037u64, |hash, c| {
                    (hash ^ u64::from(c)).wrapping_mul(1099511628211)
                })
        };
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&hash("sunshine-virtual-display-a:").to_le_bytes());
        bytes[8..].copy_from_slice(&hash("sunshine-virtual-display-b:").to_le_bytes());
        bytes[6] = (bytes[6] & 0x0f) | 0x50;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        bytes
    }

    fn get_persistent_guid() -> [u8; 16] {
        get_stable_guid("sunshine-ensure")
    }

    fn uses_sunshine_driver() -> bool {
        dhhost::uses_sunshine_driver()
    }

    pub fn resolve_stable_device_id(
        stable_id: &str,
        preferred: &str,
        client_name: &str,
    ) -> Option<String> {
        let sunshine = uses_sunshine_driver();
        if !sunshine && stable_id.is_empty() {
            return vdbackend::resolve_active_device_id(
                Driver::Sudovda,
                preferred,
                client_name,
                false,
            );
        }
        let guid = to_guid(if stable_id.is_empty() {
            [0; 16]
        } else {
            get_stable_guid(stable_id)
        });
        if sunshine {
            sunshine_vd::resolve_stable_device_id(guid, stable_id, preferred, client_name, false)
        } else {
            sudovda::resolve_stable_device_id(guid, stable_id)
        }
    }

    pub fn does_render_adapter_match(guid: [u8; 16], context: &str) -> bool {
        unsafe { (windows().does_render_adapter_match)(&guid, context.into()) }
    }

    pub fn supports_catalog() -> bool {
        uses_sunshine_driver() && sunshine_vd::supports_catalog()
    }

    /// The current create-backend choice does not identify an existing capture. Keep
    /// inspecting Sunshine until its last owned lease has been released.
    pub fn allows_shared_catalog_capture() -> bool {
        (!uses_sunshine_driver() && !sunshine_vd::has_owned_displays())
            || sunshine_vd::allows_shared_capture()
    }

    fn does_catalog_match(
        guid: [u8; 16],
        width: u32,
        height: u32,
        requested_only: bool,
    ) -> Option<bool> {
        if !uses_sunshine_driver() && !sunshine_vd::has_owned_displays() {
            return (!requested_only).then_some(true);
        }
        sunshine_vd::does_catalog_match(to_guid(guid), width, height, requested_only)
    }

    /// Host-owned probe displays are disabled, so an encoder probe uses a physical display or
    /// synthetic surfaces
    pub fn has_physical_display() -> bool {
        let present =
            !vdbackend::get_physical_display_names(Driver::of(uses_sunshine_driver())).is_empty();
        if !present {
            info!("Encoder probe deferred until a requesting client owns a usable display.");
        }
        present
    }

    fn get_display_session(s: &LaunchSession, config: &Config) -> Option<display_request::Session> {
        serde_json::from_value(s.get_display_json(config))
            .inspect_err(|e| error!("Invalid display request session: {e}"))
            .ok()
    }

    /// Some(whether the APPLY succeeded), none when the session asks for no display change
    fn apply_session(
        s: &LaunchSession,
        cancel: &dyn Fn() -> bool,
        stream_start: Option<Instant>,
    ) -> Option<bool> {
        let request = display_request::build_request(&get_display_session(s, &get_config())?)?;
        Some(dhhost::apply(
            &request,
            Some(cancel),
            stream_start.is_some(),
            stream_start,
            stream_start.is_none(),
        ))
    }

    pub fn apply(s: &LaunchSession, startup: &Startup) -> Option<bool> {
        apply_session(s, &|| startup.is_cancelled(), Some(startup.deadline))
    }

    /// A physical target takes the client's HDR profile here; a virtual display takes it at creation
    pub fn apply_physical_hdr_profile(s: &LaunchSession) {
        let Some(profile) = s
            .hdr_profile
            .as_deref()
            .filter(|profile| !profile.is_empty() && !s.virtual_display)
        else {
            return;
        };
        let active_output = get_active_output();
        sudovda::apply_physical_hdr_profile(
            Driver::of(uses_sunshine_driver()),
            Some(&s.client_name),
            Some(profile),
            Some(active_output.as_str()).filter(|output| !output.is_empty()),
        );
    }

    fn get_client_label(s: &LaunchSession, shared: bool, config: &Config) -> String {
        let host = &config.sunshine_name;
        if shared {
            return if host.is_empty() {
                "Sunshine Shared Display".into()
            } else {
                format!("{host} Shared")
            };
        }
        [&s.client_name, &s.device_name]
            .into_iter()
            .find(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                if host.is_empty() {
                    "Sunshine".into()
                } else {
                    host.clone()
                }
            })
    }

    fn apply_framegen_refresh(s: &mut LaunchSession, uses_virtual_display: bool, config: &Config) {
        (
            s.framegen_refresh_rate,
            s.framegen_refresh_millihz,
            s.framegen_refresh_multiplier,
            s.framegen_fixed_refresh,
        ) = s.get_framegen_refresh(uses_virtual_display, config);
        // Only the virtual display's own rate changes when an override or the OS limit changes it;
        // the stream's FPS and game limiter stay
        if uses_virtual_display
            && let Some(millihz) = get_display_session(s, config)
                .and_then(|session| session.get_virtual_display_refresh())
        {
            s.framegen_refresh_millihz = Some(millihz);
            s.framegen_refresh_rate = Some(rounded_fps_from_millihz(millihz));
            s.framegen_refresh_multiplier = 1;
            s.framegen_fixed_refresh = true;
        }
    }

    fn clear_virtual_display(s: &mut LaunchSession) {
        s.virtual_display = false;
        s.virtual_display_guid_bytes = [0; 16];
        s.virtual_display_device_id.clear();
        s.virtual_display_ready_since = None;
        s.virtual_display_hdr_enabled = None;
    }

    struct Params {
        guid: [u8; 16],
        width: u32,
        height: u32,
        fps: u32,
        base_fps_millihz: u32,
        requested_resolution_only: bool,
        framegen_refresh_active: bool,
        framegen_refresh_multiplier: i32,
        hdr_requested: Option<bool>,
        client_uid: String,
        client_name: String,
        hdr_profile: Option<String>,
        /// The display recovery watches
        display: Created,
    }

    /// Recovery must recreate the exact display request that capture is about to own. In
    /// particular, source-display resolution/HDR and fractional frame-generation refresh survive
    /// pause and retained-display Resume.
    fn get_params(
        s: &LaunchSession,
        guid: [u8; 16],
        client_uid: String,
        client_name: String,
        config: &Config,
    ) -> Params {
        let (mut width, mut height) = s.resolution_override.unwrap_or((
            if s.width > 0 { s.width } else { 1920 },
            if s.height > 0 { s.height } else { 1080 },
        ));
        let mut hdr_requested = None;
        if let Some(initial) =
            get_display_session(s, config).and_then(|session| session.get_initial_configuration())
        {
            let (initial_width, initial_height) = initial.resolution.unwrap_or_default();
            if initial_width > 0 && initial_height > 0 {
                (width, height) = (initial_width as i32, initial_height as i32);
                info!("Virtual display initial resolution resolved from display configuration.");
            }
            if let Some(hdr) = initial.hdr {
                hdr_requested = Some(hdr);
                info!("Virtual display creation HDR state aligned with source-display policy.");
            }
        }
        let framegen_millihz = s.framegen_refresh_millihz.filter(|millihz| *millihz > 0);
        let framegen_rate = s.framegen_refresh_rate.filter(|rate| *rate > 0);
        let base_fps_millihz = match framegen_millihz {
            Some(millihz) if s.framegen_fixed_refresh => millihz,
            _ if s.client_display_refresh_millihz > 0 => s.client_display_refresh_millihz,
            _ if s.fps > 0 => saturating_refresh_millihz(s.fps as u32, 1000),
            _ => 0,
        };
        // rtsp_stream::effective_display_refresh_millihz
        let mut fps = match (framegen_millihz, framegen_rate) {
            (Some(millihz), _) => millihz,
            _ if s.client_display_refresh_millihz > 0 => s.client_display_refresh_millihz,
            (_, Some(rate)) => saturating_refresh_millihz(rate as u32, 1000),
            _ if s.fps > 0 => saturating_refresh_millihz(s.fps as u32, 1000),
            _ => 0,
        };
        if fps == 0 {
            fps = 60000;
        }
        let framegen_refresh_active = framegen_millihz.is_some() || framegen_rate.is_some();
        let framegen_refresh_multiplier = if framegen_refresh_active {
            s.framegen_refresh_multiplier.max(1)
        } else {
            1
        };
        if base_fps_millihz > 0 && framegen_refresh_multiplier > 1 {
            fps = fps.max(saturating_refresh_millihz(
                base_fps_millihz,
                framegen_refresh_multiplier,
            ));
        }
        Params {
            guid,
            width: width as u32,
            height: height as u32,
            fps,
            base_fps_millihz,
            requested_resolution_only: s.requested_resolution_only,
            framegen_refresh_active,
            framegen_refresh_multiplier,
            hdr_requested,
            client_uid,
            client_name,
            hdr_profile: s.hdr_profile.clone(),
            display: Created::default(),
        }
    }

    /// (requested, descriptor) millihertz
    fn get_creation_refresh(params: &Params, config: &Config) -> (u32, u32) {
        let multiplier = if params.framegen_refresh_active {
            params.framegen_refresh_multiplier
        } else {
            1
        };
        let requested = params.fps.max(saturating_refresh_millihz(
            params.base_fps_millihz,
            multiplier,
        ));
        // Pre-24H2 IddCx rejects horizontal scan frequencies above 1 MHz. Our driver uses total
        // height == active height. Unknown OS versions use the older limit.
        let maximum = match config.windows_build {
            Some(build) if build >= 26100 => u32::MAX,
            _ => 1_000_000_000 / params.height.max(1),
        };
        let limited = requested.min(maximum);
        // A capped maximum is not necessarily a multiple of the client rate.
        // Advertise that exact rate so APPLY does not fall back to a static mode.
        (
            limited,
            if limited != requested || params.base_fps_millihz == 0 {
                limited
            } else {
                params.base_fps_millihz
            },
        )
    }

    enum DriverRequest {
        Sunshine(sunshine_vd::Request),
        Sudovda(sudovda::Request),
    }

    fn get_request(
        params: &Params,
        replace_existing: bool,
        preserve_peers: bool,
        config: &Config,
    ) -> DriverRequest {
        let (refresh_millihz, descriptor_millihz) = get_creation_refresh(params, config);
        if !uses_sunshine_driver() {
            return DriverRequest::Sudovda(sudovda::Request {
                client_uid: Some(params.client_uid.clone()),
                client_name: Some(params.client_name.clone()),
                hdr_profile: params.hdr_profile.clone(),
                width: params.width,
                height: params.height,
                fps: params.fps,
                refresh_millihz,
                guid: to_guid(params.guid),
                replace_existing,
                preserve_peers,
            });
        }
        DriverRequest::Sunshine(sunshine_vd::Request {
            client_uid: Some(params.client_uid.clone()),
            client_name: Some(params.client_name.clone()),
            hdr_profile: params.hdr_profile.clone(),
            width: params.width,
            height: params.height,
            fps: params.fps,
            refresh_millihz,
            descriptor_millihz,
            guid: to_guid(params.guid),
            hdr_requested: params.hdr_requested,
            replace_existing,
            preserve_peers,
            requested_resolution_only: params.requested_resolution_only,
        })
    }

    fn create_virtual_display(
        params: &Params,
        replace_existing: bool,
        preserve_peers: bool,
        config: &Config,
    ) -> Option<Created> {
        let _scope = vdisplay::enter_mutation()?;
        match get_request(params, replace_existing, preserve_peers, config) {
            DriverRequest::Sunshine(request) => request.create(),
            DriverRequest::Sudovda(_) if params.requested_resolution_only => None,
            DriverRequest::Sudovda(request) => request.create(),
        }
    }

    /// A recovery monitor waiting for its stream's admission
    pub struct Recovery {
        session: LaunchSession,
        params: Params,
    }

    pub fn schedule_recovery(recovery: Recovery) {
        let Recovery { session, params } = recovery;
        let guid = to_guid(params.guid);
        let session = Mutex::new(session);
        let callbacks = vdbackend::RecoveryCallbacks {
            should_abort: Box::new(move || {
                !if uses_sunshine_driver() {
                    sunshine_vd::is_tracked(guid)
                } else {
                    sudovda::is_tracked(guid)
                }
            }),
            on_success: Box::new(move |created, cancelled| {
                publish_recovery(
                    &mut session.lock().unwrap_or_else(PoisonError::into_inner),
                    created,
                    cancelled,
                )
            }),
        };
        match get_request(&params, true, false, &get_config()) {
            DriverRequest::Sunshine(request) => {
                sunshine_vd::schedule_recovery_monitor(request, params.display, callbacks)
            }
            DriverRequest::Sudovda(request) => {
                sudovda::schedule_recovery_monitor(request, params.display, callbacks)
            }
        }
    }

    /// Republishes the recreated display to its session; the rollback undoes the output override
    fn publish_recovery(
        s: &mut LaunchSession,
        created: &Created,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let mut lease = None;
        let published = (|| {
            if cancelled() {
                return None;
            }
            if let Some(device_id) = created.device_id.as_ref().filter(|id| !id.is_empty()) {
                s.virtual_display_device_id.clone_from(device_id);
                if cancelled() {
                    return None;
                }
                let device_id = to_cstring(device_id);
                lease = Some(unsafe { (windows().set_output_override_lease)(device_id.as_ptr()) });
            }
            if cancelled() {
                return None;
            }
            s.virtual_display_ready_since = created.ready_since;
            s.virtual_display_hdr_enabled = created.hdr_enabled;
            if s.virtual_display {
                let mut applied = false;
                for attempt in 1..=5u64 {
                    if cancelled() {
                        return None;
                    }
                    dhhost::disarm(Some(cancelled), None, false);
                    if cancelled() {
                        return None;
                    }
                    // This recovery worker is torn down with the session, so it
                    // keeps the short shutdown-class helper IPC timeouts.
                    let delay = Duration::from_millis(250 + (attempt - 1) * 250);
                    match apply_session(s, cancelled, None) {
                        None => {
                            warn!(
                                "Virtual display recovery: failed to rebuild display helper request after recreation (attempt {attempt}/5)."
                            );
                        }
                        Some(true) => {
                            info!(
                                "Virtual display recovery: re-applied session display configuration (including exclusivity) after recreation."
                            );
                            applied = true;
                            break;
                        }
                        Some(false) => {
                            if cancelled() {
                                return None;
                            }
                            warn!(
                                "Virtual display recovery: display helper apply failed after recreation (attempt {attempt}/5)."
                            );
                        }
                    }
                    if crate::vdriver::wait_unless(delay, cancelled) {
                        return None;
                    }
                }
                if !cancelled() {
                    (windows().request_capture_reinit)();
                }
                if cancelled() {
                    return None;
                }
                info!(
                    "Virtual display recovery: requested capture reinit to pick up recreated display{}",
                    if applied {
                        "."
                    } else {
                        " (apply did not succeed)."
                    }
                );
            }
            Some(())
        })();
        match (published, lease) {
            (Some(()), lease) => lease.map(|lease| {
                Box::new(move || (windows().clear_output_override_lease)(lease))
                    as Box<dyn FnOnce() + Send>
            }),
            (None, Some(lease)) => {
                (windows().clear_output_override_lease)(lease);
                None
            }
            (None, None) => None,
        }
    }

    /// A paused stream cancels crash recovery while no capture owns the display. Retained-display
    /// Resume stages a fresh worker with its session snapshot, then publishes it only after RTSP
    /// accepts the pending capture owner. This keeps failed Resume requests idle and closes the
    /// cancel/rearm handoff race.
    pub fn stage_recovery(
        staged: &mut Option<Recovery>,
        s: &LaunchSession,
        owner: &str,
        guid: [u8; 16],
        device_id: &str,
        config: &Config,
    ) {
        if owner.is_empty() || device_id.is_empty() {
            return;
        }
        let mut session = s.clone();
        session.client_uuid = owner.into();
        session.unique_id = owner.into();
        session.virtual_display = true;
        session.client_requests_virtual_display = true;
        session.client_virtual_display_override = Some(true);
        session.virtual_display_mode_override = Some(PER_CLIENT);
        session.output_name_override = None;
        session.virtual_display_device_id = device_id.into();
        session.virtual_display_ready_since = Some(Instant::now());
        session.virtual_display_hdr_enabled = None;
        (
            session.framegen_refresh_rate,
            session.framegen_refresh_millihz,
            session.framegen_refresh_multiplier,
            session.framegen_fixed_refresh,
        ) = s.get_framegen_refresh(true, config);
        let label = get_client_label(&session, false, config);
        let mut params = get_params(&session, guid, owner.into(), label, config);
        params.display = Created {
            device_id: Some(device_id.into()),
            confirmed_active: true,
            ..Default::default()
        };
        *staged = Some(Recovery { session, params });
    }

    fn reserve_identity(s: &mut LaunchSession, shared: bool) -> bool {
        if shared || s.role != Role::Game || s.normal_vdd_identity_token != 0 {
            return true;
        }
        let mut reservation = RawReservation::default();
        unsafe {
            (platform().reserve_identity)(
                s.client_uuid.as_str().into(),
                s.client_name.as_str().into(),
                s.width,
                s.height,
                s.fps,
                s.is_hdr_requested(),
                &mut reservation,
            )
        };
        if !reservation.accepted {
            s.normal_vdd_capacity_rejected = true;
            s.virtual_display_failed = true;
            warn!(
                "Rejecting per-client virtual display because the virtual display client limit has been reached."
            );
            return false;
        }
        s.normal_vdd_identity_token = reservation.token;
        s.normal_vdd_identity_newly_reserved = reservation.newly_reserved;
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        s: &mut LaunchSession,
        audio: &mut AudioHold,
        no_active_sessions: bool,
        mut allow_display_changes: bool,
        rollback: &mut Rollback,
        recovery: Option<&mut Option<Recovery>>,
        startup: &mut Startup,
        config: &Config,
    ) {
        // This must precede even virtual-display creation: changing topology can
        // remove a monitor's audio endpoint before the later helper APPLY.
        audio.capture_and_attach(&mut s.holds.audio);
        let preserve_owned_peers = recovery.is_some();
        let sunshine = uses_sunshine_driver();
        let mut app_output_override = s
            .output_name_override
            .as_deref()
            .map(|output| trim(output).to_owned());
        // Some(true) virtual, Some(false) physical, none inherits
        let mut app_display_override = None;
        if app_output_override.as_ref().is_some_and(|output| {
            !output.is_empty() && is_virtual_display_selection(output, !sunshine)
        }) {
            s.virtual_display = true;
            app_display_override = Some(true);
            app_output_override = None;
        } else if app_output_override.is_some() {
            app_display_override = Some(false);
        }
        s.virtual_display_recreated_on_demand = false;
        s.virtual_display_needs_resume_apply = false;

        let config_requests_virtual = s.get_virtual_display_mode(config) != DISABLED;
        let client_requests_virtual = s
            .client_virtual_display_override
            .unwrap_or(s.client_requests_virtual_display);
        let session_requests_virtual = s.app_virtual_screen == Some(true);
        let launch_requests_physical = s.client_virtual_display_override == Some(false);
        let mut request_virtual_display = app_display_override.unwrap_or(
            (config_requests_virtual && !launch_requests_physical)
                || s.virtual_display
                || session_requests_virtual,
        ) || client_requests_virtual;
        let shared = s.get_virtual_display_mode(config) == SHARED;
        let shared_guid = read_string(|context, write| {
            unsafe { (windows().get_shared_guid)(context, write) };
            true
        })
        .unwrap_or_default();
        let shared_uuid = parse_uuid(&shared_guid)
            .filter(|_| shared)
            .unwrap_or_else(get_persistent_guid);
        let stable_id = if shared {
            format_uuid(shared_uuid)
        } else if !s.client_uuid.is_empty() {
            s.client_uuid.clone()
        } else {
            s.unique_id.clone()
        };
        let stable_guid = get_stable_guid(&stable_id);
        let has_app_output_override = app_output_override.is_some();

        s.virtual_display_catalog_error.clear();
        if no_active_sessions
            && sunshine_vd::has_owned_displays()
            && (!request_virtual_display || shared)
            && !allows_shared_catalog_capture()
        {
            s.virtual_display_catalog_error =
                "The retained private catalog requires its owner's private bundled display; the existing target was preserved.".into();
            return;
        }
        if !no_active_sessions && !allows_shared_catalog_capture() {
            s.virtual_display_catalog_error =
                "Unable to verify that the current capture display has an unrestricted catalog; this client cannot share it.".into();
            return;
        }
        if s.requested_resolution_only
            && (!request_virtual_display
                || shared
                || s.client_uuid.is_empty()
                || !sunshine
                || !no_active_sessions
                || s.role != Role::Game)
        {
            s.requested_resolution_only = false;
        }
        if s.requested_resolution_only && !supports_catalog() {
            s.virtual_display_catalog_error =
                "Requested-resolution catalog is unavailable: the opened bundled virtual display producer must support control protocol 3.8 or later.".into();
            return;
        }
        // The producer owns an immutable catalog. On retained resume, compare it
        // before the cached-device shortcut. Opt-out also replaces a restricted
        // monitor.
        if request_virtual_display && no_active_sessions {
            let desired = get_params(
                s,
                stable_guid,
                stable_id.clone(),
                s.client_name.clone(),
                config,
            );
            let matches = does_catalog_match(
                stable_guid,
                desired.width,
                desired.height,
                s.requested_resolution_only,
            );
            if matches.is_none() {
                // The bundled driver on this host predates the catalog query (it
                // cannot answer it at all). Fall back to replacing the retained
                // display instead of refusing the launch.
                warn!(
                    "Unable to verify the retained virtual display catalog; replacing the target instead of preserving it."
                );
            }
            if !sunshine && sunshine_vd::has_owned_displays() {
                s.virtual_display_catalog_error =
                    "The retained Sunshine display still belongs to the bundled provider; select that provider before resuming. The target was preserved.".into();
                return;
            }
            if (matches != Some(true) || s.requested_resolution_only) && !allow_display_changes {
                allow_display_changes = true;
                s.virtual_display_recreated_on_demand = true;
            }
        }
        debug!("Display helper: preparing session display request.");

        if !no_active_sessions {
            let previous_device_id = std::mem::take(&mut s.virtual_display_device_id);
            clear_virtual_display(s);
            s.virtual_display_failed = request_virtual_display;
            s.virtual_display_recreated_on_demand = false;
            s.virtual_display_needs_resume_apply = false;
            if request_virtual_display {
                if !reserve_identity(s, shared) {
                    return;
                }
                let existing =
                    resolve_stable_device_id(&stable_id, &previous_device_id, &s.client_name);
                match existing {
                    Some(device)
                        if does_render_adapter_match(
                            stable_guid,
                            "active RTSP/shared virtual display reuse",
                        ) =>
                    {
                        s.virtual_display = true;
                        s.virtual_display_failed = false;
                        s.virtual_display_device_id = device;
                        s.virtual_display_ready_since = Some(Instant::now());
                        apply_framegen_refresh(s, true, config);
                        info!(
                            "Display helper: another session is active; joining its validated virtual capture target."
                        );
                    }
                    Some(_) => error!(
                        "Existing virtual display does not match the configured capture adapter; refusing to claim shared-session virtual-display reuse."
                    ),
                    None => warn!(
                        "Another session is active, but no reusable virtual display was found for this request."
                    ),
                }
            } else {
                apply_framegen_refresh(s, false, config);
                info!(
                    "Display helper: another session is active; joining its existing capture target without display changes."
                );
            }
            return;
        }

        if has_app_output_override && !client_requests_virtual {
            request_virtual_display = false;
            s.virtual_display_mode_override.get_or_insert(DISABLED);
        }

        if !allow_display_changes {
            if !request_virtual_display {
                match &app_output_override {
                    Some(output) => {
                        set_output_override(Some(output));
                        rollback.output_override = true;
                        apply_framegen_refresh(s, false, config);
                        info!("Display helper: preserving configured output selection for resume.");
                    }
                    None => debug!("Display helper: skipping virtual display changes for resume."),
                }
                return;
            }
            if !reserve_identity(s, shared) {
                return;
            }
            if let Some(existing) =
                resolve_stable_device_id(&stable_id, &s.virtual_display_device_id, &s.client_name)
            {
                if does_render_adapter_match(stable_guid, "RTSP resume virtual display reuse") {
                    s.virtual_display = true;
                    s.virtual_display_failed = false;
                    s.virtual_display_device_id.clone_from(&existing);
                    s.virtual_display_ready_since = Some(Instant::now());
                    s.virtual_display_hdr_enabled = None;
                    s.virtual_display_needs_resume_apply = true;
                    set_output_override(Some(&existing));
                    rollback.output_override = true;
                    apply_framegen_refresh(s, true, config);
                    if !shared
                        && s.normal_vdd_identity_token != 0
                        && let Some(recovery) = recovery
                    {
                        stage_recovery(recovery, s, &stable_id, stable_guid, &existing, config);
                    }
                    info!("Display helper: preserving virtual display capture target for resume.");
                    debug!(
                        "Display helper: preserving capture target and refreshing display state for resume."
                    );
                    return;
                }
                s.virtual_display = false;
                s.virtual_display_failed = true;
                s.virtual_display_device_id.clear();
                s.virtual_display_ready_since = None;
                s.virtual_display_hdr_enabled = None;
                warn!(
                    "Display helper: existing resume virtual display is on a different or unknown adapter; recreating it on demand."
                );
            }
            info!(
                "Display helper: resume requested virtual display capture but no reusable virtual display was found; recreating one on demand."
            );
            s.virtual_display_recreated_on_demand = true;
        }

        // Snapshot current display state BEFORE any display enumeration.
        // Display discovery can activate external dummy plugs, which would
        // pollute the snapshot used for session restore.
        if !dhhost::snapshot(Some(&|| startup.is_cancelled()), Some(startup.deadline)) {
            warn!("Display helper snapshot before session start was not accepted.");
        }
        if let Some(output) = &app_output_override {
            set_output_override(Some(output));
            rollback.output_override = true;
            info!("Display helper: app-specific output selection requested.");
        }
        debug!("Display helper: evaluating virtual-display policy.");
        let requested_output = get_active_output();
        let mut preserve_requested_output = false;
        if !request_virtual_display {
            const MISSING: u8 = 1;
            const INACTIVE: u8 = 2;
            let state = unsafe { (windows().get_output_state)(requested_output.as_str().into()) };
            preserve_requested_output = matches!(state, 0 | 4);
            if !requested_output.is_empty() && state == MISSING {
                warn!(
                    "Display helper: requested output is unavailable; initializing virtual display instead."
                );
                request_virtual_display |= !has_app_output_override;
            } else if state == INACTIVE {
                // If the helper cannot run to activate it (no signed-in user session), fall back to
                // a virtual display so capture can still start.
                if !(windows().is_helper_session_available)() {
                    warn!(
                        "Display helper: requested output is inactive and cannot be activated; initializing virtual display instead."
                    );
                    request_virtual_display |= !has_app_output_override;
                } else {
                    // A helper session alone does not activate an output: VerifyOnly
                    // preserves its inactive topology, and disabled sends no APPLY.
                    preserve_requested_output = s
                        .dd_config_option_override
                        .unwrap_or(config.configuration_option)
                        >= ENSURE_ACTIVE;
                    info!(
                        "{}",
                        if preserve_requested_output {
                            "Display helper: inactive output activation will be attempted."
                        } else {
                            "Display helper: inactive output will be left unchanged by policy."
                        }
                    );
                }
            }
        }
        // The selected output may be an existing VDD. Reuse the validation above;
        // a second, physical-only enumeration must not take ownership away from
        // that target (or from the helper that is about to activate it).
        if !request_virtual_display
            && !preserve_requested_output
            && (windows().should_auto_enable_virtual_display)()
        {
            info!("No physical monitors detected. Automatically enabling virtual display.");
            request_virtual_display = true;
        }
        apply_framegen_refresh(s, request_virtual_display, config);
        if request_virtual_display {
            // A new virtual-display session supersedes the prior session's restore.
            // Disarm it before any driver mutation.
            startup.disarm();
            let restoring = dhhost::is_restore_in_progress(
                Some(&|| startup.is_cancelled()),
                Some(startup.deadline),
            );
            // Recheck after the liveness probe before admitting mutation.
            if startup.is_cancelled() || restoring {
                warn!(
                    "Display helper: virtual display creation deferred because physical display restoration is still in progress; using physical fallback for this session."
                );
                clear_virtual_display(s);
                s.virtual_display_failed = true;
                apply_framegen_refresh(s, false, config);
                return;
            }
        }
        if !request_virtual_display {
            clear_virtual_display(s);
            s.virtual_display_failed = false;
            return;
        }
        if !reserve_identity(s, shared) {
            return;
        }
        create(s, rollback, shared, preserve_owned_peers, config);
    }

    /// Creates the session's virtual display and arms its recovery
    fn create(
        s: &mut LaunchSession,
        rollback: &mut Rollback,
        shared: bool,
        preserve_owned_peers: bool,
        config: &Config,
    ) {
        let lease = (windows().set_adapter_hint)();
        if lease != 0 {
            rollback.adapter_hint = Some(lease);
        }
        let status = (windows().ensure_driver)();
        if status != STATUS_OK {
            warn!(
                "SudaVDA driver unavailable (status={status}). Continuing with best-effort virtual display creation."
            );
        }
        let session_uuid = if shared {
            let persisted = read_string(|context, write| {
                unsafe { (windows().get_shared_guid)(context, write) };
                true
            })
            .unwrap_or_default();
            let uuid = parse_uuid(&persisted).unwrap_or_else(|| {
                let generated = get_persistent_guid();
                let text = format_uuid(generated);
                unsafe { (windows().set_shared_guid)(text.as_str().into()) };
                generated
            });
            s.unique_id = format_uuid(uuid);
            uuid
        } else if let Some(uuid) = parse_uuid(&s.unique_id) {
            uuid
        } else {
            let uuid = get_persistent_guid();
            s.unique_id = format_uuid(uuid);
            uuid
        };
        let (uuid_source, guid) = if !shared && !s.client_uuid.is_empty() {
            debug!("Using paired-client display identity for virtual display.");
            (s.client_uuid.clone(), get_stable_guid(&s.client_uuid))
        } else {
            debug!("Using session identity for virtual display.");
            (format_uuid(session_uuid), session_uuid)
        };
        s.virtual_display_guid_bytes = guid;
        let label = get_client_label(s, shared, config);
        let mut params = get_params(s, guid, uuid_source.clone(), label.clone(), config);
        if s.virtual_display_layout_override
            .unwrap_or(config.virtual_display_layout)
            != EXCLUSIVE
        {
            // HTTP capability discovery can retain a temporary virtual display. The
            // stream creation path removes that probe before it creates the session
            // display, so never carry any existing virtual identity into the stream
            // baseline. The request helper adds exactly the new session display.
            s.virtual_display_topology_snapshot = Some(dhhost::get_physical_topology());
            // Capture physical monitor refresh rates before VD creation so they can be
            // restored after the virtual display is configured (VD creation at (0,0) can
            // cause Windows to reset other monitors' refresh rates).
            s.pre_virtual_display_refresh_rates = read_string(|context, write| {
                unsafe { (windows().get_refresh_rates)(context, write) };
                true
            })
            .and_then(|rates| serde_json::from_str::<BTreeMap<String, (u32, u32)>>(&rates).ok())
            .filter(|rates| !rates.is_empty());
        } else {
            s.virtual_display_topology_snapshot = None;
        }
        if let Some(_scope) = vdisplay::enter_mutation() {
            if uses_sunshine_driver() {
                sunshine_vd::set_feeding(true);
            } else {
                crate::vdriver::set_sudovda_feeding(true);
            }
        }
        // The client's own scaling, if it asked (a phone wants more than a monitor).
        // Matching the primary display is resolved before the virtual display
        // joins the desktop, so windows keep their scale moving onto it.
        let mut scale_percent = s.display_scale_percent;
        if scale_percent <= 0 && config.virtual_display_scale_percent == -2 {
            scale_percent = vdisplay::get_primary_scale_percent().unwrap_or(0) as i32;
            info!("Virtual display scale: matching the primary display at {scale_percent}%.");
        }
        (windows().set_client_scale_percent)(scale_percent);
        let preserve_peers = preserve_owned_peers || !get_topology_clients(false).is_empty();
        let Some(created) = create_virtual_display(&params, !shared, preserve_peers, config) else {
            clear_virtual_display(s);
            s.virtual_display_failed = true;
            s.framegen_refresh_rate = None;
            s.framegen_refresh_millihz = None;
            s.framegen_refresh_multiplier = 1;
            s.framegen_fixed_refresh = false;
            if s.requested_resolution_only {
                s.virtual_display_catalog_error =
                    "Requested-resolution virtual display creation or producer-state verification failed; no full-catalog fallback was accepted.".into();
            }
            warn!("Virtual display creation failed.");
            return;
        };
        s.virtual_display = true;
        s.virtual_display_failed = false;
        s.virtual_display_device_id = created
            .device_id
            .clone()
            .filter(|id| !id.is_empty())
            .or_else(|| {
                resolve_stable_device_id(&uuid_source, &s.virtual_display_device_id, &label)
            })
            .unwrap_or_default();
        if !s.virtual_display_device_id.is_empty() {
            set_output_override(Some(&s.virtual_display_device_id));
            rollback.output_override = true;
            if lease != 0 {
                (windows().mark_adapter_hint_ready)(lease);
            }
        }
        s.virtual_display_ready_since = created.ready_since;
        s.virtual_display_hdr_enabled = created.hdr_enabled;
        info!("Virtual display created.");
        params.display = Created {
            device_id: Some(s.virtual_display_device_id.clone()).filter(|id| !id.is_empty()),
            ..created
        };
        schedule_recovery(Recovery {
            session: s.clone(),
            params,
        });
    }
}
