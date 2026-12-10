use serde::Deserialize;

pub const WM_FULLSCREEN: i32 = 0;
pub const WM_WINDOWED: i32 = 2;

pub const AC_51_SURROUND: i32 = 1;
pub const AC_71_SURROUND: i32 = 2;

pub const VCC_AUTO: i32 = 0;
pub const VCC_FORCE_H264: i32 = 1;
pub const VCC_FORCE_HEVC: i32 = 2;
pub const VCC_FORCE_HEVC_HDR_DEPRECATED: i32 = 3;
pub const VCC_FORCE_AV1: i32 = 4;
pub const VCC_FORCE_PYROWAVE: i32 = 5;

pub const VDS_AUTO: i32 = 0;
pub const VDS_FORCE_HARDWARE: i32 = 1;
pub const VDS_FORCE_SOFTWARE: i32 = 2;

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct HelperConfig {
    pub identity: Identity,
    pub host: Host,
    pub app: App,
    pub settings: Settings,
    pub display_origin: Option<[i32; 2]>,
    pub max_duration_ms: u32,
    pub test_input_period_ms: u32,
    pub test_window: Option<[i32; 4]>,
    pub app_window: Option<AppWindow>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Identity {
    pub unique_id: String,
    pub certificate_pem: String,
    pub private_key_pem: String,
}

#[derive(Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct Host {
    pub name: String,
    pub uuid: String,
    pub address: String,
    pub port: u16,
    pub https_port: u16,
    pub server_cert_pem: String,
    pub app_version: String,
    pub gfe_version: String,
    pub gpu_model: String,
    pub is_nvidia_server_software: bool,
    pub server_codec_mode_support: i32,
    pub max_luma_pixels_hevc: i32,
    pub current_game_id: i32,
    pub has_apollo_extensions: bool,
    pub apollo_permissions: u32,
    pub server_commands: Vec<String>,
}

impl Default for Host {
    fn default() -> Self {
        Host {
            name: String::new(),
            uuid: String::new(),
            address: String::new(),
            port: 47989,
            https_port: 47984,
            server_cert_pem: String::new(),
            app_version: String::new(),
            gfe_version: String::new(),
            gpu_model: String::new(),
            is_nvidia_server_software: false,
            server_codec_mode_support: moonlight_common::SCM_H264,
            max_luma_pixels_hevc: 0,
            current_game_id: 0,
            has_apollo_extensions: false,
            apollo_permissions: 0,
            server_commands: Vec::new(),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(dead_code)]
pub struct App {
    pub id: i32,
    pub name: String,
    pub uuid: String,
    pub hdr_supported: bool,
}

#[derive(Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct AppWindow {
    pub icon_png_base64: String,
    pub dpi: i32,
    pub points_per_px: f64,
    pub desk: bool,
    pub standby: bool,
    pub screen: Option<[i32; 4]>,
}

impl Default for AppWindow {
    fn default() -> Self {
        AppWindow { icon_png_base64: String::new(), dpi: 96, points_per_px: 0.0, desk: true, standby: false, screen: None }
    }
}

#[derive(Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct Settings {
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    pub fractional_fps: f64,
    pub bitrate_kbps: i32,
    pub unlock_bitrate: bool,
    pub auto_adjust_bitrate: bool,
    pub enable_vsync: bool,
    pub frame_pacing: bool,
    pub enable_hdr: bool,
    pub enable_yuv444: bool,
    pub show_performance_overlay: bool,
    pub window_mode: i32,
    pub use_virtual_display: bool,
    pub vrr_capture: bool,
    pub resolution_scale_factor: i32,
    pub clipboard_sync: bool,
    pub audio_config: i32,
    pub play_audio_on_host: bool,
    pub mute_on_focus_loss: bool,
    pub absolute_mouse_mode: bool,
    pub absolute_touch_mode: bool,
    pub swap_mouse_buttons: bool,
    pub reverse_scroll_direction: bool,
    pub mouse_sensitivity_x: f64,
    pub mouse_sensitivity_y: f64,
    pub capture_sys_keys_mode: i32,
    pub multi_controller: bool,
    pub swap_face_buttons: bool,
    pub gamepad_mouse: bool,
    pub background_gamepad: bool,
    pub quit_app_after: bool,
    pub connection_warnings: bool,
    pub configuration_warnings: bool,
    pub rich_presence: bool,
    pub keep_awake: bool,
    pub video_decoder_selection: i32,
    pub video_codec_config: i32,
    pub renderer_selection: i32,
    pub packet_size: i32,
    pub detect_network_blocking: bool,
    pub hide_host_cursor: bool,
    pub app_window_efficient_encoding: bool,
    pub app_window_quiet_idle: bool,
    pub trackpad_gestures: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            width: 1920,
            height: 1080,
            fps: 60,
            fractional_fps: 0.0,
            bitrate_kbps: get_default_bitrate(1920, 1080, 60, false),
            unlock_bitrate: false,
            auto_adjust_bitrate: true,
            enable_vsync: true,
            frame_pacing: false,
            enable_hdr: false,
            enable_yuv444: false,
            show_performance_overlay: false,
            window_mode: if cfg!(target_os = "macos") { 1 } else { WM_FULLSCREEN },
            use_virtual_display: false,
            vrr_capture: false,
            resolution_scale_factor: 100,
            clipboard_sync: false,
            audio_config: 0,
            play_audio_on_host: false,
            mute_on_focus_loss: false,
            absolute_mouse_mode: false,
            absolute_touch_mode: true,
            swap_mouse_buttons: false,
            reverse_scroll_direction: false,
            mouse_sensitivity_x: 1.0,
            mouse_sensitivity_y: 1.0,
            capture_sys_keys_mode: 0,
            multi_controller: true,
            swap_face_buttons: false,
            gamepad_mouse: true,
            background_gamepad: false,
            quit_app_after: false,
            connection_warnings: true,
            configuration_warnings: true,
            rich_presence: true,
            keep_awake: true,
            video_decoder_selection: VDS_AUTO,
            video_codec_config: VCC_AUTO,
            renderer_selection: 0,
            packet_size: 0,
            detect_network_blocking: true,
            hide_host_cursor: false,
            app_window_efficient_encoding: false,
            app_window_quiet_idle: false,
            trackpad_gestures: true,
        }
    }
}

pub fn get_default_bitrate(width: i32, height: i32, fps: i32, yuv444: bool) -> i32 {
    // Don't scale bitrate linearly beyond 60 FPS. It's definitely not a linear
    // bitrate increase for frame rate once we get to values that high.
    let frame_rate_factor = (if fps <= 60 { fps as f32 } else { (fps as f32 / 60.0).sqrt() * 60.0 }) / 30.0;
    let table: [(i32, f32); 6] =
        [(640 * 360, 1.0), (854 * 480, 2.0), (1280 * 720, 5.0), (1920 * 1080, 10.0), (2560 * 1440, 20.0), (3840 * 2160, 40.0)];
    let pixels = width * height;
    let mut resolution_factor = table[table.len() - 1].1;
    for (i, &(p, factor)) in table.iter().enumerate() {
        if pixels == p {
            resolution_factor = factor;
            break;
        }
        if pixels < p {
            resolution_factor = match i {
                0 => factor,
                _ => {
                    let (prev_p, prev_factor) = table[i - 1];
                    (pixels - prev_p) as f32 / (p - prev_p) as f32 * (factor - prev_factor) + prev_factor
                }
            };
            break;
        }
    }
    if yuv444 {
        resolution_factor *= 2.0;
    }
    (resolution_factor * frame_rate_factor).round() as i32 * 1000
}
