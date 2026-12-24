//! The effective settings: the command line, applying the config, and the runtime overrides apps
//! and clients apply on top.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};

use log::{info, warn};
use parking_lot::RawRwLock;
use parking_lot::lock_api::{RawRwLock as _, RawRwLockRecursive as _};
use serde::{Deserialize, Deserializer};

use crate::build_info;
use crate::config::{self, Vars};
#[cfg(unix)]
use crate::platform as system;
#[cfg(windows)]
use crate::{dhhost, hotkeys, launch, virtual_display, win, win as system};
use crate::rtsp::launches;
use crate::{history, host_stats, state};

/// Never freed, so that the settings can be copied
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Text(&'static [u8]);

impl Text {
    pub fn new(text: &[u8]) -> Text {
        static STRINGS: Mutex<BTreeSet<&'static [u8]>> = Mutex::new(BTreeSet::new());
        let text = text.split(|&c| c == 0).next().unwrap_or_default();
        let mut strings = STRINGS.lock().unwrap();
        let text = match strings.get(text) {
            Some(text) => *text,
            None => {
                let text: &'static [u8] = Box::leak(text.into());
                strings.insert(text);
                text
            }
        };
        Text(text)
    }

    pub fn to_bytes(self) -> &'static [u8] {
        self.0
    }

    pub fn to_str(self) -> String {
        String::from_utf8_lossy(self.0).into_owned()
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|text| Text::new(text.as_bytes()))
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Sw {
    pub sw_preset: Text,
    pub sw_tune: Text,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Nv {
    /// 1 to 7, higher is slower
    pub quality_preset: i32,
    /// 0: single pass, 1: a preliminary pass in quarter resolution, 2: in full
    pub two_pass: i32,
    pub vbv_percentage_increase: i32,
    pub adaptive_quantization: bool,
    pub h264_cavlc: bool,
    /// 0: up to the driver, 1: forced, 2: disabled
    pub split_encode_mode: i32,
}

/// NVENC's legacy FFmpeg options
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NvLegacy {
    pub preset: i32,
    pub multipass: i32,
    pub h264_coder: i32,
    pub aq: i32,
    pub vbv_percentage_increase: i32,
    pub split_encode_mode: i32,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Qsv {
    pub qsv_preset: Option<i32>,
    pub qsv_cavlc: Option<i32>,
    pub qsv_slow_hevc: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Amd {
    pub amd_usage_h264: Option<i32>,
    pub amd_usage_hevc: Option<i32>,
    pub amd_usage_av1: Option<i32>,
    pub amd_rc_h264: Option<i32>,
    pub amd_rc_hevc: Option<i32>,
    pub amd_rc_av1: Option<i32>,
    pub amd_qvbr_quality_level: Option<i32>,
    pub amd_enforce_hrd: Option<i32>,
    pub amd_quality_h264: Option<i32>,
    pub amd_quality_hevc: Option<i32>,
    pub amd_quality_av1: Option<i32>,
    pub amd_preanalysis: Option<i32>,
    pub amd_vbaq: Option<i32>,
    pub amd_coder: i32,
    pub amd_ltr_frames: i32,
    pub amd_input_queue_size: i32,
    pub amd_smart_access_video: Option<i32>,
    pub amd_lowlatency_mode: Option<i32>,
    pub amd_high_motion_quality_boost: Option<i32>,
    pub amd_av1_screen_content: Option<i32>,
    pub amd_av1_latency_mode: Option<i32>,
    pub amd_av1_tiles: i32,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Vt {
    pub vt_allow_sw: i32,
    pub vt_require_sw: i32,
    pub vt_realtime: i32,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Vaapi {
    pub strict_rc_buffer: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Vk {
    pub tune: i32,
    pub rc_mode: i32,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct RtxHdr {
    pub enabled: bool,
    pub sdr_brightness: i32,
    pub contrast: i32,
    pub saturation: i32,
    pub middle_gray: i32,
    pub peak_brightness: i32,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Workarounds {
    pub dummy_plug_hdr10: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Dd {
    pub configuration_option: i32,
    pub refresh_rate_option: i32,
    pub hdr_option: i32,
    pub hdr_request_override: i32,
    pub config_revert_delay: i64,
    pub remove_virtual_display_after_restore: bool,
    pub config_revert_on_disconnect: bool,
    pub paused_virtual_display_timeout_secs: i32,
    pub snapshot_restore_hotkey: i32,
    pub snapshot_restore_hotkey_modifiers: u32,
    pub end_stream_hotkey: i32,
    pub end_stream_hotkey_modifiers: u32,
    pub use_sunshine_virtual_display_driver: bool,
    pub activate_virtual_display: bool,
    pub virtual_display_scale_percent: i32,
    pub virtual_display_permanent_count: i32,
    pub virtual_display_permanent_count_configured: bool,
    pub wa: Workarounds,
    pub vulkan_hdr_layer: bool,
    pub wayland_hdr_compatibility: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Video {
    pub qp: i32,
    pub hevc_mode: i32,
    pub av1_mode: i32,
    pub pyrowave: bool,
    pub min_threads: i32,
    pub sw: Sw,
    pub nv: Nv,
    pub nv_realtime_hags: bool,
    pub nv_opengl_vulkan_on_dxgi: bool,
    pub nv_sunshine_high_power_mode: bool,
    #[serde(skip)]
    pub nv_legacy: NvLegacy,
    pub qsv: Qsv,
    pub amd: Amd,
    pub vt: Vt,
    pub vaapi: Vaapi,
    pub vk: Vk,
    pub rtx_hdr: RtxHdr,
    pub capture: Text,
    pub encoder: Text,
    pub adapter_name: Text,
    pub adapter_pnp_id: Text,
    pub output_name: Text,
    pub virtual_display_mode: i32,
    pub virtual_display_layout: i32,
    pub virtual_display_max_clients: i32,
    pub remote_monitor_mute_audio: bool,
    pub remote_monitor_disconnect_on_stream_end: bool,
    pub remote_monitor_disconnect_on_client_disconnect: bool,
    pub remote_monitor_terminate_on_first_request: bool,
    pub remote_monitor_confirm_app_replacement: bool,
    pub dd: Dd,
    pub max_bitrate: i32,
    pub minimum_fps_target: f64,
    pub capture_immediate: bool,
    pub wgc_pacing_smoothing: bool,
    pub wgc_direct_encoder_input: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Audio {
    pub sink: Text,
    pub virtual_sink: Text,
    pub stream: bool,
    pub install_steam_drivers: bool,
    pub sink_capture_only: bool,
    pub format: Text,
    pub high_quality_audio: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Stream {
    pub ping_timeout: i64,
    pub fec_percentage: i32,
    pub video_max_batch_size_kb: i32,
    pub pacing_batch_demand_limit: bool,
    pub host_adaptive_pacing: bool,
    pub pyrowave_critical_fec_percentage: i32,
    pub lan_encryption_mode: i32,
    pub wan_encryption_mode: i32,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Nvhttp {
    pub origin_web_ui_allowed: Text,
    pub pkey: Text,
    pub cert: Text,
    pub sunshine_name: Text,
    pub file_state: Text,
    pub vibeshine_file_state: Text,
    pub external_ip: Text,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Input {
    pub gamepad: Text,
    pub ds4_back_as_touchpad_click: bool,
    pub motion_as_ds4: bool,
    pub touchpad_as_ds4: bool,
    pub ds5_inputtino_randomize_mac: bool,
    pub proton_dualsense_compatibility: bool,
    pub dualsense_haptics_gain: f64,
    pub keyboard_mouse_backend: Text,
    pub always_send_scancodes: bool,
    pub native_pen_touch: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct FrameLimiter {
    pub enable: bool,
    pub provider: Text,
    pub fps_limit_millihz: u32,
    pub mangohud_preset: Text,
    pub mangohud_always_show_graph: bool,
    pub mangohud_limiter_method: Text,
    pub disable_vsync: bool,
    pub virtual_display_capture_mode: i32,
}

impl FrameLimiter {
    pub fn is_virtual_display_limiter_enabled(&self) -> bool {
        self.virtual_display_capture_mode != 1
    }

    pub fn get_virtual_display_refresh_multiplier(&self) -> i32 {
        match self.virtual_display_capture_mode {
            0 => 4,
            2 => 2,
            _ => 1,
        }
    }

    /// The virtual display's exact refresh that replaces the multiplier, 0 for none. Clients that
    /// requested VRR pace playback from the RTP timestamps, so the automatic mode uses it for them.
    pub fn get_virtual_display_fixed_refresh(&self, is_vrr_requested: bool) -> u32 {
        match self.virtual_display_capture_mode {
            3 => 1_000_000,
            0 if is_vrr_requested => 1_000_000,
            _ => 0,
        }
    }

    /// Virtual displays keep a high refresh rate, and the capture takes more frames while a game
    /// is on one
    #[cfg(windows)]
    pub fn is_game_aware_refresh_enabled(&self) -> bool {
        // Enabled and VRR
        [0, 3].contains(&self.virtual_display_capture_mode)
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Rtss {
    pub frame_limit_type: Text,
    pub allow_virtual_display_override: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Sunshine {
    pub min_log_level: i32,
    pub flags: u32,
    #[serde(skip)]
    pub config_file: Text,
    pub port: u16,
    pub address_family: Text,
    pub bind_address: Text,
    pub log_file: Text,
    pub system_tray: bool,
    pub session_history_enabled: bool,
    pub session_history_ttl_days: i32,
    pub session_history_db_size_limit_mb: i32,
    pub realtime_stats_enabled: bool,
    pub realtime_stats_poll_interval_ms: i32,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct AppFocus {
    pub attempts: i32,
    pub timeout_secs: i32,
    pub exit_on_first: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
pub struct Settings {
    pub video: Video,
    pub audio: Audio,
    pub stream: Stream,
    pub nvhttp: Nvhttp,
    pub input: Input,
    pub frame_limiter: FrameLimiter,
    pub rtss: Rtss,
    pub sunshine: Sunshine,
    pub app_focus: AppFocus,
}

static SETTINGS: LazyLock<Mutex<Settings>> = LazyLock::new(Mutex::default);

/// The settings a stream replaces until it ends, none to keep the configured ones
#[cfg(windows)]
#[derive(Clone, Copy)]
pub struct StreamSettings {
    pub enable_frame_limiter: bool,
    pub frame_limiter_provider: Option<Text>,
    pub rtss_frame_limit_type: Option<Text>,
    pub capture: Option<Text>,
}

#[cfg(windows)]
impl StreamSettings {
    fn swap(&mut self, settings: &mut Settings) {
        std::mem::swap(
            &mut self.enable_frame_limiter,
            &mut settings.frame_limiter.enable,
        );
        for (own, field) in [
            (
                &mut self.frame_limiter_provider,
                &mut settings.frame_limiter.provider,
            ),
            (
                &mut self.rtss_frame_limit_type,
                &mut settings.rtss.frame_limit_type,
            ),
            (&mut self.capture, &mut settings.video.capture),
        ] {
            if let Some(own) = own {
                std::mem::swap(own, field);
            }
        }
    }
}

/// The configured settings that the stream's replaced; only accessed under SETTINGS
#[cfg(windows)]
static REPLACED: Mutex<Option<StreamSettings>> = Mutex::new(None);

/// Replaces settings until it's called with none. An apply in between keeps the stream's.
#[cfg(windows)]
pub fn set_stream_settings(stream: Option<StreamSettings>) {
    let mut settings = SETTINGS.lock().unwrap();
    let mut replaced = REPLACED.lock().unwrap();
    if let Some(mut configured) = replaced.take() {
        configured.swap(&mut settings);
    }
    *replaced = stream.map(|mut stream| {
        stream.swap(&mut settings);
        stream
    });
}

/// The settings of the last apply
pub fn get() -> Settings {
    *SETTINGS.lock().unwrap()
}

/// Session start and resume read the settings under it while an apply holds it exclusively
static GATE: RawRwLock = RawRwLock::INIT;
static DEFERRED: AtomicBool = AtomicBool::new(false);
static CONTROL_PEER_TIMEOUT: AtomicU32 = AtomicU32::new(0);
static COMMAND_LINE: Mutex<Vars> = Mutex::new(Vars::new());
/// The config file and command line of the last apply, without runtime overrides
static BASE: Mutex<Option<Vars>> = Mutex::new(None);
/// The capture adapter's name and PnP ID when the first stream started
static ACTIVE_ADAPTER: Mutex<Option<(String, String)>> = Mutex::new(None);
static OVERRIDES: Mutex<Vars> = Mutex::new(Vars::new());
static OUTPUT: RwLock<OutputOverride> = RwLock::new(OutputOverride {
    output: None,
    lease: 0,
    next_lease: 0,
    #[cfg(windows)]
    deferred: None,
    #[cfg(windows)]
    deferred_lease: 0,
});

/// A lease makes a rollback conditional, so an older recovery can't clear a newer session's
/// override
struct OutputOverride {
    output: Option<Text>,
    lease: u64,
    next_lease: u64,
    /// Waits for the lock screen to clear
    #[cfg(windows)]
    deferred: Option<Text>,
    #[cfg(windows)]
    deferred_lease: u64,
}

fn read_vars() -> Vars {
    let path = config::to_path(get().sunshine.config_file.to_bytes());
    let mut vars = config::parse(&String::from_utf8_lossy(
        &fs::read(path).unwrap_or_default(),
    ));
    merge_overrides(&mut vars, &COMMAND_LINE.lock().unwrap());
    *BASE.lock().unwrap() = Some(vars.clone());
    vars
}

/// True if it copied them
fn copy_apps(path: &str) -> Result<bool, String> {
    if Path::new(path).exists() {
        return Ok(false);
    }
    fs::copy(format!("{}/apps.json", build_info::ASSETS), path)
        .map(|_| true)
        .map_err(|e| format!("couldn't copy the default apps to {path}: {e}"))
}

fn apply(vars: Vars) -> Result<(), String> {
    let appdata = system::get_appdata().to_string_lossy().into_owned();
    #[cfg(windows)]
    copy_apps(&format!("{appdata}/apps.json"))?;
    let gamepads: &[&str] = if cfg!(windows) {
        &[
            "auto",
            "x360",
            "ds4",
            "vhf",
            "vhf_xbox",
            "vhf_xbox_one",
            "vhf_ds4",
            "vhf_ds5",
            "usbip_ds5",
            "vhf_switch",
            "vhf_steam",
        ]
    } else if cfg!(target_os = "macos") {
        &[""]
    } else {
        &["auto", "xone", "ds4", "ds5", "switch"]
    };

    let current = get();
    let nvhttp = &current.nvhttp;
    let context = config::Context {
        vars,
        nvhttp: [
            ("origin_web_ui_allowed", nvhttp.origin_web_ui_allowed),
            ("pkey", nvhttp.pkey),
            ("cert", nvhttp.cert),
            ("sunshine_name", nvhttp.sunshine_name),
            ("file_state", nvhttp.file_state),
            ("vibeshine_file_state", nvhttp.vibeshine_file_state),
            ("external_ip", nvhttp.external_ip),
        ]
        .map(|(key, value)| (key.into(), value.to_str()))
        .into(),
        appdata,
        host_name: system::get_host_name(),
        gamepads,
        default_gamepad: if cfg!(feature = "steamos") {
            "xone"
        } else {
            gamepads[0]
        },
        min_log_level: if build_info::is_prerelease() { 1 } else { 2 },
    };
    let resolved = config::resolve(context).map_err(|e| e.to_string_lossy().into_owned())?;
    let mut settings: Settings =
        serde_json::from_value(resolved.clone()).map_err(|e| e.to_string())?;

    settings.sunshine.config_file = current.sunshine.config_file;
    if resolved["virtual_display_mode_configured"] == false {
        // The virtual display needs Windows 11's capture, and Linux a provisioned connector
        #[cfg(windows)]
        let supported = win::get_build_number().is_none_or(|build| build >= 22000);
        #[cfg(target_os = "linux")]
        let supported = crate::linux_display::is_kernel_pool_available();
        #[cfg(any(windows, target_os = "linux"))]
        if !supported {
            settings.video.virtual_display_mode = 0;
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let nv = &settings.video.nv;
        settings.video.nv_legacy = NvLegacy {
            preset: nv.quality_preset + 11,
            multipass: if matches!(nv.two_pass, 1 | 2) {
                nv.two_pass
            } else {
                0
            },
            h264_coder: if nv.h264_cavlc { 2 } else { 1 },
            aq: nv.adaptive_quantization.into(),
            vbv_percentage_increase: nv.vbv_percentage_increase,
            split_encode_mode: match nv.split_encode_mode {
                1 => 1,
                2 => 15,
                _ => 0,
            },
        };
    }
    {
        let mut applied = SETTINGS.lock().unwrap();
        #[cfg(windows)]
        if let Some(stream) = REPLACED.lock().unwrap().as_mut() {
            stream.swap(&mut applied);
            stream.swap(&mut settings);
        }
        *applied = settings;
    }
    #[cfg(target_os = "linux")]
    crate::video::linux::update_rtx_hdr_settings();
    #[cfg(windows)]
    {
        let dd = &settings.video.dd;
        hotkeys::set_end_stream(dd.end_stream_hotkey, dd.end_stream_hotkey_modifiers);
        hotkeys::set_restore(
            dd.snapshot_restore_hotkey,
            dd.snapshot_restore_hotkey_modifiers,
        );
    }

    let file_apps = resolved["stream"]["file_apps"].as_str().unwrap_or_default();
    if copy_apps(file_apps)?
        && let Ok(metadata) = fs::metadata(file_apps)
    {
        let mut permissions = metadata.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(permissions.mode() | 0o600);
        }
        #[cfg(windows)]
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(file_apps, permissions);
    }

    crate::steam::apply();
    #[cfg(target_os = "linux")]
    crate::lutris::apply();
    CONTROL_PEER_TIMEOUT.store(
        resolved["control_peer_timeout"]
            .as_u64()
            .unwrap_or_default() as u32,
        Ordering::Release,
    );
    Ok(())
}

/// What the command line asks for
#[derive(PartialEq)]
pub enum Launch {
    Server,
    Help,
    Command {
        name: String,
        arguments: Vec<String>,
    },
    /// Of the Start Menu
    #[cfg(windows)]
    Shortcut,
    #[cfg(windows)]
    ShortcutAdmin,
}

/// Parses the command line and applies the config, which can fail, unless the help is asked for
pub fn init(arguments: &[OsString]) -> (Launch, Result<(), String>) {
    let appdata = system::get_appdata();
    let name = if cfg!(target_os = "linux") {
        "vibeshine.conf"
    } else {
        "sunshine.conf"
    };
    let mut config_file = appdata.join(name).into_os_string();
    let mut launch = Launch::Server;
    let mut command_line = Vars::new();
    for (index, argument) in arguments.iter().enumerate() {
        let arg = argument.as_encoded_bytes();
        match arg {
            b"--help" => return (Launch::Help, Ok(())),
            #[cfg(windows)]
            b"--shortcut" if launch != Launch::ShortcutAdmin => launch = Launch::Shortcut,
            #[cfg(windows)]
            b"--shortcut" => {}
            #[cfg(windows)]
            b"--shortcut-admin" => launch = Launch::ShortcutAdmin,
            [b'-', b'-', name @ ..] => {
                // After a shortcut's flag it does nothing
                if launch == Launch::Server && !name.is_empty() {
                    let arguments = arguments[index + 1..].iter();
                    launch = Launch::Command {
                        name: String::from_utf8_lossy(name).into_owned(),
                        arguments: arguments
                            .map(|argument| argument.to_string_lossy().into_owned())
                            .collect(),
                    };
                }
                break;
            }
            [b'-', flags @ ..] => {
                // The config's flags replace these, so they're only validated
                let unknown: Vec<char> = flags
                    .iter()
                    .filter(|flag| !b"012p".contains(flag))
                    .map(|&flag| flag.into())
                    .collect();
                unknown
                    .iter()
                    .for_each(|flag| warn!("config: Unrecognized flag: [{flag}]"));
                if !unknown.is_empty() {
                    return (Launch::Help, Ok(()));
                }
            }
            _ if !arg.contains(&b'=') => config_file = argument.clone(),
            _ => {
                let vars = config::parse(&String::from_utf8_lossy(arg));
                if vars.is_empty() {
                    return (Launch::Help, Ok(()));
                }
                command_line.extend(vars);
            }
        }
    }
    SETTINGS.lock().unwrap().sunshine.config_file = Text::new(config_file.as_encoded_bytes());

    let _ = fs::create_dir_all(&appdata);
    if !Path::new(&config_file).exists() {
        let _ = fs::File::create(&config_file);
    }
    *COMMAND_LINE.lock().unwrap() = command_line;
    let result = apply(read_vars());
    if result.is_ok() {
        // The display helper reads them at the next logon without the host
        state::save_display_settings();
    }
    (launch, result)
}

pub struct ReadGate(());

impl Drop for ReadGate {
    fn drop(&mut self) {
        unsafe { leave_read_gate() };
    }
}

/// # Safety
/// The calling side entered it with a ReadGate it forgot
pub unsafe fn leave_read_gate() {
    unsafe { GATE.unlock_shared() };
}

pub fn enter_read_gate() -> ReadGate {
    GATE.lock_shared_recursive();
    ReadGate(())
}

/// None while an apply runs, on this thread too
pub fn try_enter_read_gate() -> Option<ReadGate> {
    GATE.try_lock_shared_recursive().then_some(ReadGate(()))
}

/// Applies the config file and runtime overrides; capture runs before a display revert
pub fn apply_now(capture: Option<&mut dyn FnMut()>) {
    struct WriteGate;
    impl Drop for WriteGate {
        fn drop(&mut self) {
            unsafe { GATE.unlock_exclusive() };
        }
    }
    GATE.lock_exclusive();
    let _gate = WriteGate;
    if let Err(e) = apply_hot(capture) {
        warn!("Hot apply_config_now failed: {e}");
    }
}

fn apply_hot(capture: Option<&mut dyn FnMut()>) -> Result<(), String> {
    let old_dd = config::get_setting("video", "dd");
    let old = get().sunshine;

    let mut vars = read_vars();
    let overrides = OVERRIDES.lock().unwrap().clone();
    merge_overrides(&mut vars, &overrides);
    apply(vars)?;

    let new = get().sunshine;
    if new.session_history_enabled != old.session_history_enabled
        && launches::has_activity(true)
    {
        info!("Hot-apply: deferring session history enablement change until active sessions end.");
        SETTINGS.lock().unwrap().sunshine.session_history_enabled = old.session_history_enabled;
        DEFERRED.store(true, Ordering::Release);
    }
    if new.realtime_stats_enabled != old.realtime_stats_enabled
        || new.realtime_stats_poll_interval_ms != old.realtime_stats_poll_interval_ms
    {
        host_stats::reload_settings();
    }
    history::reload_settings();
    if new.min_log_level != old.min_log_level && new.log_file.to_str() == old.log_file.to_str() {
        server_log::set_min_severity(new.min_log_level);
        #[cfg(windows)]
        crate::video::ffmpeg::log::init(new.min_log_level);
    }
    state::save_display_settings();

    let new_dd = config::get_setting("video", "dd");
    let dd_changed = [
        "configuration_option",
        "resolution_option",
        "refresh_rate_option",
        "hdr_option",
        "hdr_request_override",
        "manual_resolution",
        "manual_refresh_rate",
        "config_revert_delay",
        "config_revert_on_disconnect",
        "paused_virtual_display_timeout_secs",
        "use_sunshine_virtual_display_driver",
        "activate_virtual_display",
        "virtual_display_scale_percent",
        "virtual_display_permanent_count",
        "virtual_display_permanent_count_configured",
        "virtual_display_outputs",
        "snapshot_exclude_devices",
        "wa",
    ]
    .iter()
    .any(|key| old_dd[key] != new_dd[key]);
    if dd_changed && !launches::has_activity(true) && overrides.is_empty() {
        if let Some(capture) = capture {
            capture();
        }
        let _cleanup = crate::session::runtime::reserve_cleanup();
        info!(
            "Hot-apply: DD configuration changed with no active sessions; reverting cached display state."
        );
        let disabled_now = new_dd["configuration_option"] == 0;
        let allow_disabled_recovery = old_dd["configuration_option"] != 0 && disabled_now;
        #[cfg(windows)]
        crate::dhhost::revert(true, false, allow_disabled_recovery, false, false);
        #[cfg(target_os = "linux")]
        crate::linux_display::revert();
        if allow_disabled_recovery {
            info!("Hot-apply: DD configuration changed to disabled.");
        } else if !disabled_now {
            info!(
                "Hot-apply: DD configuration updated. New settings will take effect on next stream."
            );
        }
    }
    Ok(())
}

pub fn mark_deferred_reload() {
    DEFERRED.store(true, Ordering::Release);
}

/// Applies a deferred reload once nothing streams
pub fn apply_deferred() {
    if !launches::has_activity(true) && DEFERRED.swap(false, Ordering::AcqRel) {
        apply_now(None);
    }
}

pub fn get_control_peer_timeout() -> u32 {
    CONTROL_PEER_TIMEOUT.load(Ordering::Acquire)
}

/// The adapter name and PnP ID are one value: a layer with a name alone selects the legacy
/// first-description match, and a PnP ID without a name is ignored
pub fn merge_overrides(vars: &mut Vars, overrides: &Vars) {
    for (name, value) in overrides {
        if name != "adapter_pnp_id" {
            let value = if name == "encoder" {
                config::canonicalize_encoder(value)
            } else {
                value
            };
            vars.insert(name.clone(), value.to_owned());
        }
    }
    let Some(name) = overrides.get("adapter_name") else {
        return;
    };
    match overrides.get("adapter_pnp_id") {
        Some(id) if !name.is_empty() && !id.is_empty() => {
            vars.insert("adapter_pnp_id".into(), id.clone())
        }
        _ => vars.remove("adapter_pnp_id"),
    };
}

fn get_adapter(vars: &Vars) -> (String, String) {
    let name = vars.get("adapter_name").cloned().unwrap_or_default();
    let id = match vars.get("adapter_pnp_id") {
        Some(id) if !name.is_empty() => id.clone(),
        _ => String::new(),
    };
    (name, id)
}

/// Whether a stream with these overrides would capture on the active stream's adapter
pub fn are_overrides_compatible(overrides: &Vars) -> bool {
    let Some((active_name, active_id)) = ACTIVE_ADAPTER.lock().unwrap().clone() else {
        return false;
    };
    let Some(base) = BASE.lock().unwrap().clone() else {
        return false;
    };
    let (name, id) = get_adapter(if overrides.contains_key("adapter_name") {
        overrides
    } else {
        &base
    });
    name == active_name && id.eq_ignore_ascii_case(&active_id)
}

/// Called with the read gate held, so both come from one apply
pub fn record_active_adapter() {
    let video = get().video;
    *ACTIVE_ADAPTER.lock().unwrap() =
        Some((video.adapter_name.to_str(), video.adapter_pnp_id.to_str()));
}

/// The session's guide button key and controller from the config and its app and client
/// overrides, never from the runtime overrides of the stream that owns the capture
pub fn get_guide_button(app: &Vars, client: &Vars) -> (i32, i32) {
    let base = BASE.lock().unwrap().clone().unwrap_or_default();
    let get = |name, maximum| {
        [client, app, &base]
            .iter()
            .find_map(|layer| layer.get(name))
            .map(|value| config::parse_int(value))
            .filter(|value| (0..=maximum).contains(value))
            .unwrap_or(0)
    };
    (
        get("guide_button_key", 255),
        get("guide_button_controller", 15),
    )
}

fn normalize_key(key: &str) -> Option<&str> {
    let key = if key == "nvenc_force_split_encode" {
        "nvenc_split_encode"
    } else {
        key
    };
    (!key.is_empty()
        && key.len() <= 128
        && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
    .then_some(key)
}

/// Replaces the runtime overrides, keeping only the stream and session settings apps and clients
/// may change: global identity, network, file, updater, launcher sync and install path settings
/// could lock the host up or surprise
pub fn set_overrides(overrides: &Vars) {
    let mut filtered = Vars::new();
    for (key, value) in overrides {
        let Some(key) = normalize_key(key).filter(|key| {
            [
                // Input
                "controller",
                "gamepad",
                "ds4_back_as_touchpad_click",
                "motion_as_ds4",
                "touchpad_as_ds4",
                "back_button_timeout",
                "guide_button_key",
                "guide_button_controller",
                "keyboard",
                "key_repeat_delay",
                "key_repeat_frequency",
                "always_send_scancodes",
                "key_rightalt_to_key_win",
                "mouse",
                "high_resolution_scrolling",
                "native_pen_touch",
                "keybindings",
                "ds5_inputtino_randomize_mac",
                "proton_dualsense_compatibility",
                "dualsense_haptics_gain",
                // Stream audio and video, display automation
                "audio_sink",
                "audio_sink_capture_only",
                "virtual_sink",
                "stream_audio",
                "adapter_name",
                "adapter_pnp_id",
                "dd_configuration_option",
                "dd_resolution_option",
                "dd_manual_resolution",
                "dd_refresh_rate_option",
                "dd_manual_refresh_rate",
                "dd_hdr_option",
                "dd_hdr_request_override",
                "dd_config_revert_delay",
                "dd_config_revert_on_disconnect",
                "dd_paused_virtual_display_timeout_secs",
                "dd_always_restore_from_golden",
                "dd_snapshot_exclude_devices",
                "dd_snapshot_restore_hotkey",
                "dd_snapshot_restore_hotkey_modifiers",
                "dd_use_sunshine_virtual_display_driver",
                "dd_activate_virtual_display",
                "dd_virtual_display_scale",
                "dd_virtual_display_permanent_count",
                "virtual_display_outputs",
                "dd_mode_remapping",
                "dd_wa_dummy_plug_hdr10",
                "max_bitrate",
                "minimum_fps_target",
                "capture_immediate",
                // Codec and capture negotiation
                "fec_percentage",
                "video_max_batch_size_kb",
                "pacing_batch_demand_limit",
                "host_adaptive_pacing",
                "pyrowave_critical_fec_percentage",
                "qp",
                "min_threads",
                "hevc_mode",
                "av1_mode",
                "capture",
                "encoder",
                // Frame limiter
                "frame_limiter_enable",
                "frame_limiter_provider",
                "frame_limiter_fps_limit",
                "frame_limiter_auto_virtual_framegen",
                "rtss_frame_limit_type",
                "frame_limiter_disable_vsync",
                // Encoder tuning
                "nvenc_preset",
                "nvenc_twopass",
                "nvenc_spatial_aq",
                "nvenc_split_encode",
                "nvenc_vbv_increase",
                "nvenc_realtime_hags",
                "nvenc_latency_over_power",
                "nvenc_opengl_vulkan_on_dxgi",
                "nvenc_h264_cavlc",
                "qsv_preset",
                "qsv_coder",
                "qsv_slow_hevc",
                "amd_usage",
                "amd_rc",
                "amd_qvbr_quality_level",
                "amd_enforce_hrd",
                "amd_quality",
                "amd_preanalysis",
                "amd_vbaq",
                "amd_coder",
                "amd_ltr_frames",
                "amd_input_queue_size",
                "amd_smart_access_video",
                "amd_lowlatency_mode",
                "amd_high_motion_quality_boost",
                "amd_av1_screen_content",
                "amd_av1_latency_mode",
                "vt_coder",
                "vt_software",
                "vt_realtime",
                "vaapi_strict_rc_buffer",
                "vk_tune",
                "vk_rc_mode",
                "rtx_hdr",
                "rtx_hdr_force_sdr",
                "rtx_hdr_sdr_brightness",
                "rtx_hdr_contrast",
                "rtx_hdr_saturation",
                "rtx_hdr_middle_gray",
                "rtx_hdr_peak_brightness",
                "sw_preset",
                "sw_tune",
            ]
            .contains(key)
        }) else {
            continue;
        };
        let value = if key == "encoder" {
            config::canonicalize_encoder(value)
        } else {
            value
        };
        filtered
            .entry(key.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    if filtered.contains_key("adapter_pnp_id") && !filtered.contains_key("adapter_name") {
        warn!("Ignoring runtime adapter_pnp_id override without its adapter_name companion.");
        filtered.remove("adapter_pnp_id");
    } else if filtered.get("adapter_name").is_some_and(String::is_empty) {
        filtered.remove("adapter_pnp_id");
    }

    *OVERRIDES.lock().unwrap() = filtered;
}

pub fn get_overrides() -> Vars {
    OVERRIDES.lock().unwrap().clone()
}

#[cfg(windows)]
pub fn has_override(key: &str) -> bool {
    normalize_key(key).is_some_and(|key| OVERRIDES.lock().unwrap().contains_key(key))
}

pub fn is_override_enabled(key: &str) -> bool {
    normalize_key(key).is_some_and(|key| {
        OVERRIDES
            .lock()
            .unwrap()
            .get(key)
            .is_some_and(|value| config::parse_bool(value))
    })
}

/// A virtual output while the lock screen is up and a physical display can be captured instead
#[cfg(windows)]
fn should_defer_output(output: &str) -> bool {
    let accepts_sudovda_alias = !dhhost::uses_sunshine_driver();
    (launch::is_virtual_display_selection(output, accepts_sudovda_alias)
        || dhhost::is_virtual_display_output(output))
        && win::is_lock_screen_active()
        && virtual_display::has_active_physical_display()
}

/// None clears it, along with a deferred one; returns its lease
pub fn set_output_override(output: Option<&str>) -> u64 {
    let mut state = OUTPUT.write().unwrap();
    state.next_lease += 1;
    let lease = state.next_lease;
    let output = output.map(|output| Text::new(output.as_bytes()));
    #[cfg(windows)]
    if let Some(output) = output
        && should_defer_output(&output.to_str())
    {
        if state.deferred != Some(output) {
            info!("Lock screen active; deferring virtual output override until unlock.");
        }
        state.deferred = Some(output);
        state.deferred_lease = lease;
        state.output = None;
        state.lease = 0;
        drop(state);
        output_worker::schedule();
        return lease;
    }
    state.output = output;
    state.lease = if output.is_some() { lease } else { 0 };
    #[cfg(windows)]
    {
        state.deferred = None;
        state.deferred_lease = 0;
    }
    lease
}

/// Clears the override if it's still the one published with the lease
#[cfg_attr(not(windows), allow(dead_code))]
pub fn clear_output_override(lease: u64) -> bool {
    if lease == 0 {
        return false;
    }
    let mut state = OUTPUT.write().unwrap();
    let mut cleared = false;
    if state.lease == lease {
        state.output = None;
        state.lease = 0;
        cleared = true;
    }
    #[cfg(windows)]
    if state.deferred_lease == lease {
        state.deferred = None;
        state.deferred_lease = 0;
        cleared = true;
    }
    cleared
}

pub fn get_output_override() -> Option<Text> {
    OUTPUT.read().unwrap().output
}

/// The output override, else the configured output
pub fn get_active_output() -> Text {
    let state = OUTPUT.read().unwrap();
    state.output.unwrap_or_else(|| get().video.output_name)
}

/// Publishes a deferred virtual output override once the lock screen clears; main stops it
/// before configuration, display helper and mail teardown
#[cfg(windows)]
pub mod output_worker {
    use std::sync::{Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use log::{error, info, warn};

    use super::OUTPUT;
    use crate::{dhhost, win};

    struct Worker {
        stopped: bool,
        /// A deferred output arrived since the worker last looked
        pending: bool,
        thread: Option<JoinHandle<()>>,
    }

    static WORKER: Mutex<Worker> = Mutex::new(Worker {
        stopped: false,
        pending: false,
        thread: None,
    });
    static WAKE: Condvar = Condvar::new();

    pub(super) fn schedule() {
        let mut worker = WORKER.lock().unwrap();
        if worker.stopped {
            return;
        }
        worker.pending = true;
        if worker.thread.is_none() {
            match thread::Builder::new().spawn(run) {
                Ok(thread) => worker.thread = Some(thread),
                Err(e) => {
                    error!("Unable to create deferred virtual output reapply worker: {e}");
                    return;
                }
            }
        }
        drop(worker);
        WAKE.notify_all();
    }

    fn is_stopped() -> bool {
        WORKER.lock().unwrap().stopped
    }

    /// True once stopped; a new deferred output ends it early
    fn wait(timeout: Duration) -> bool {
        let worker = WORKER.lock().unwrap();
        WAKE.wait_timeout_while(worker, timeout, |worker| !worker.stopped && !worker.pending)
            .unwrap()
            .0
            .stopped
    }

    fn run() {
        while !is_stopped() {
            WORKER.lock().unwrap().pending = false;
            let has_deferred = OUTPUT
                .read()
                .unwrap()
                .deferred
                .is_some_and(|output| !output.to_str().is_empty());
            if !has_deferred {
                if wait(Duration::from_secs(24 * 3600)) {
                    return;
                }
                continue;
            }
            if win::is_lock_screen_active() {
                if wait(Duration::from_millis(250)) {
                    return;
                }
                continue;
            }
            {
                let mut state = OUTPUT.write().unwrap();
                if !state
                    .deferred
                    .is_some_and(|output| !output.to_str().is_empty())
                    || win::is_lock_screen_active()
                {
                    continue;
                }
                state.output = state.deferred.take();
                state.lease = std::mem::take(&mut state.deferred_lease);
            }
            if is_stopped() {
                return;
            }
            info!("Lock screen cleared; applied deferred virtual output override.");

            // An APPLY can reinitialize capture itself, so it goes before the retarget
            if dhhost::has_pending_apply() {
                let deadline = Instant::now() + Duration::from_secs(8);
                while !is_stopped() && dhhost::has_pending_apply() && Instant::now() < deadline {
                    dhhost::apply_pending(Some(&is_stopped));
                    if wait(Duration::from_millis(250)) {
                        return;
                    }
                }
                if !is_stopped() && dhhost::has_pending_apply() {
                    warn!(
                        "Deferred virtual output override applied, but deferred display-helper APPLY is still pending; proceeding with capture retarget."
                    );
                }
            }
            if is_stopped() {
                return;
            }
            crate::launch::request_capture_reinit();
            info!("Requested capture reinit after deferred virtual output override reapply.");
        }
    }

    pub fn stop() {
        WORKER.lock().unwrap().stopped = true;
        WAKE.notify_all();
    }

    pub fn join() {
        stop();
        let thread = WORKER.lock().unwrap().thread.take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}
