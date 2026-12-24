//! Limits a stream's frame rate with MangoHud or Proton, and prepares the environment games start
//! with

use std::collections::HashSet;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use std::{env, fs};

use log::{debug, error, info, warn};

use super::{RawRequest, Request, normalize_framegen_provider, parse_linux_provider};
use crate::apps::{App, Env};
use crate::launch::LaunchSession;
use crate::mangohud::{self, Limit, format_limit};
use crate::settings::{self, Settings};
use crate::steam::{self, SessionLaunchPolicy};
use crate::{display_power, providers, spawn};

#[repr(C)]
#[derive(Clone, Copy)]
struct Platform {
    /// Whether the host itself runs in a Wayland session
    is_wayland: extern "C" fn() -> bool,
    is_gamescope_selected: extern "C" fn() -> bool,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

fn platform() -> &'static Platform {
    PLATFORM
        .get()
        .expect("rust_frame_limiter_init wasn't called")
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_frame_limiter_init(platform: *const Platform) {
    let _ = PLATFORM.set(unsafe { *platform });
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum ColorMode {
    Sdr,
    Sdr10,
    Hdr,
}

impl ColorMode {
    fn get_name(self) -> &'static str {
        match self {
            ColorMode::Sdr => "sdr",
            ColorMode::Sdr10 => "sdr10",
            ColorMode::Hdr => "hdr",
        }
    }
}

/// Whether games get native Wayland HDR. The mode is the resolved one: neither a 10-bit SDR stream
/// nor an unavailable HDR output is a reason for a game to expose HDR.
fn resolve_wayland_hdr(settings: &Settings, mode: ColorMode, forces_sdr: bool) -> bool {
    if !settings.video.dd.wayland_hdr_compatibility {
        return false;
    }
    // The machine host captures through KMS without a session of its own
    let is_wayland = (platform().is_wayland)()
        || env::var_os("VIBESHINE_SESSION_TYPE").is_some_and(|session| session == "wayland");
    let is_enabled = is_wayland && mode == ColorMode::Hdr;
    if !is_enabled {
        let reason = if mode == ColorMode::Sdr10 {
            "10-bit SDR preferred"
        } else if forces_sdr {
            "HDR disabled by the final session/display policy"
        } else if !is_wayland {
            "the active session is not Wayland"
        } else {
            "session resolved to SDR"
        };
        debug!("Wayland HDR compatibility skipped: {reason}.");
    }
    is_enabled
}

/// What a stream or an app launch asks of games started outside the host
#[derive(Clone, Copy)]
struct Policy {
    limit_millihz: u32,
    uses_virtual_display: bool,
    color_mode: ColorMode,
    has_wayland_hdr: bool,
}

/// The limit in millihertz, 0 if the settings don't limit it
fn get_enabled_limit(settings: &Settings, millihz: u32, uses_virtual_display: bool) -> u32 {
    let limiter = &settings.frame_limiter;
    let provider = parse_linux_provider(&limiter.provider.to_str());
    let is_enabled = (provider.is_mangohud || provider.is_proton)
        && (limiter.enable
            || (uses_virtual_display && limiter.is_virtual_display_limiter_enabled()));
    if is_enabled { millihz } else { 0 }
}

/// The MangoHud preset, "custom" to keep the user's configuration
fn get_preset(settings: &Settings) -> String {
    let preset = settings.frame_limiter.mangohud_preset.to_str();
    if matches!(preset.as_str(), "1" | "2" | "3" | "4") {
        preset
    } else {
        "custom".into()
    }
}

fn is_early(settings: &Settings) -> bool {
    settings.frame_limiter.mangohud_limiter_method.to_bytes() == b"early"
}

/// The helper that keeps the Proton hook for external launches, until dropped
struct Lease {
    process: Child,
    output: ChildStdout,
    arguments: Vec<String>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Disconnecting makes the generation-bound broker cancel its exact transient unit, and the
        // socket policy dies with that unit
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Lease {
    /// Whether the output has something to read or was closed
    fn poll(&self, timeout_ms: i32) -> Option<i16> {
        let mut watched = libc::pollfd {
            fd: self.output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut watched, 1, timeout_ms) };
        let is_interrupted =
            result < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR);
        match result {
            0 => None,
            _ if is_interrupted => None,
            1.. => Some(watched.revents),
            _ => Some(libc::POLLERR),
        }
    }

    fn is_alive(&self) -> bool {
        self.poll(0).is_none()
    }

    /// The number of installations the helper prepared
    fn wait_until_ready(&mut self) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut line = Vec::new();
        while Instant::now() < deadline {
            let Some(events) = self.poll(100) else {
                continue;
            };
            let mut byte = [0];
            if events & libc::POLLIN == 0
                || self.output.read(&mut byte).ok() != Some(1)
                || line.len() >= 64
            {
                return None;
            }
            if byte[0] == b'\n' {
                return String::from_utf8_lossy(&line)
                    .strip_prefix("READY ")
                    .map(str::to_owned);
            }
            line.push(byte[0]);
        }
        None
    }

    fn start(arguments: Vec<String>) -> Option<(Lease, String)> {
        let mut command = Command::new(&arguments[0]);
        command
            .args(&arguments[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        display_power::prevent_descriptor_inheritance(&mut command);
        let mut process = match command.spawn() {
            Ok(process) => process,
            Err(e) => {
                warn!("Global Linux limiter: {e}");
                return None;
            }
        };
        let output = process.stdout.take()?;
        let mut lease = Lease {
            process,
            output,
            arguments,
        };
        let Some(installations) = lease.wait_until_ready() else {
            warn!(
                "Global Linux Proton stream policy could not prepare external launches; managed launches remain available."
            );
            return None;
        };
        Some((lease, installations))
    }
}

struct State {
    /// Set while the stream waits to be limited
    pending: Option<Policy>,
    stream: Option<Policy>,
    /// Keeps the external Proton hook while a launch is handed to a running Steam, before the
    /// stream starts
    application: Option<Policy>,
    lease: Option<Lease>,
}

static STATE: Mutex<State> = Mutex::new(State {
    pending: None,
    stream: None,
    application: None,
    lease: None,
});

fn lock_state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn reconcile(state: &mut State) {
    let Some(policy) = state.stream.or(state.application) else {
        state.lease = None;
        return;
    };
    let settings = settings::get();
    let provider = parse_linux_provider(&settings.frame_limiter.provider.to_str());
    let owners = [state.stream, state.application].into_iter().flatten();
    let color_mode = owners
        .clone()
        .map(|owner| owner.color_mode)
        .fold(ColorMode::Sdr, |a, b| if b > a { b } else { a });
    let has_wayland_hdr = owners
        .into_iter()
        .any(|owner| owner.color_mode == ColorMode::Hdr && owner.has_wayland_hdr);

    let has_mangohud = spawn::search_path("mangohud").is_some();
    let millihz = get_enabled_limit(&settings, policy.limit_millihz, policy.uses_virtual_display);
    let is_limited = millihz > 0 && (provider.is_proton || has_mangohud);
    let has_overlay = is_limited && has_mangohud && (!provider.is_proton || provider.has_overlay);
    let name = match (is_limited, provider.is_proton, has_overlay) {
        (false, ..) => "disabled",
        (true, true, true) => "mangohud-proton",
        (true, true, false) => "proton",
        (true, false, _) => "mangohud",
    };
    let flag = |value: bool| if value { "1" } else { "0" }.to_owned();
    let mut arguments = vec![
        name.to_owned(),
        if is_limited { millihz } else { 0 }.to_string(),
        if has_overlay {
            get_preset(&settings)
        } else {
            "custom".into()
        },
        flag(has_overlay && settings.frame_limiter.mangohud_always_show_graph),
        if is_limited && !provider.is_proton && is_early(&settings) {
            "early"
        } else {
            "late"
        }
        .to_owned(),
    ];
    if providers::is_machine_host() {
        arguments.splice(0..0, [steam::SESSION_EXEC.into(), "global-limiter".into()]);
    } else {
        let helper = "/usr/libexec/vibeshine/vibeshine-steam-launch";
        arguments.splice(0..0, [helper.into(), "--global".into()]);
        // Smooth Motion and its graphics queue, which only managed launches get
        arguments.extend([flag(false), flag(false)]);
    }
    arguments.extend([
        color_mode.get_name().into(),
        flag(has_wayland_hdr),
        flag(settings.input.proton_dualsense_compatibility),
    ]);
    if state
        .lease
        .as_ref()
        .is_some_and(|lease| lease.arguments == arguments && lease.is_alive())
    {
        return;
    }
    // The old hook must be gone before the new one is installed
    state.lease = None;
    let Some((lease, installations)) = Lease::start(arguments) else {
        return;
    };
    state.lease = Some(lease);
    let limit = if is_limited {
        format!(" with {name} limiting at {} FPS", format_limit(millihz))
    } else {
        String::new()
    };
    info!(
        "Global Linux Proton stream policy ready in {} mode{limit} for external launches ({installations} installations).",
        color_mode.get_name()
    );
    if has_wayland_hdr {
        info!("Wayland HDR compatibility enabled for external Proton application launches.");
        debug!("Wayland HDR compatibility flags applied through the session-owned Proton hook.");
    }
}

pub fn set_stream(raw: &RawRequest) {
    let settings = settings::get();
    let color_mode = match (raw.is_10_bit && !raw.forces_sdr, raw.prefers_sdr_10bit) {
        (false, _) => ColorMode::Sdr,
        (true, true) => ColorMode::Sdr10,
        (true, false) => ColorMode::Hdr,
    };
    let provider = raw.get_provider();
    let policy = Policy {
        limit_millihz: raw
            .to_request(&provider)
            .get_limit(settings.frame_limiter.fps_limit_millihz),
        uses_virtual_display: raw.uses_virtual_display,
        color_mode,
        has_wayland_hdr: resolve_wayland_hdr(&settings, color_mode, raw.forces_sdr),
    };
    lock_state().pending = Some(policy);
}

pub fn start_stream() {
    let mut state = lock_state();
    if let Some(policy) = state.pending.take() {
        state.stream = Some(policy);
        reconcile(&mut state);
    }
}

pub fn stop_stream(_keeps_rtss: bool) {
    let mut state = lock_state();
    state.stream = None;
    reconcile(&mut state);
}

/// The app no longer keeps the external Proton hook
pub fn stop_application() {
    let mut state = lock_state();
    state.application = None;
    reconcile(&mut state);
}

fn has_nvidia_present_layer() -> bool {
    static IS_INSTALLED: LazyLock<bool> = LazyLock::new(|| {
        [
            "/etc/vulkan/implicit_layer.d",
            "/usr/local/share/vulkan/implicit_layer.d",
            "/usr/share/vulkan/implicit_layer.d",
        ]
        .into_iter()
        .filter_map(|directory| fs::read_dir(directory).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|entry| fs::read(entry.path()).ok())
        .any(|manifest| {
            let manifest = String::from_utf8_lossy(&manifest);
            manifest.contains("VK_LAYER_NV_present") && manifest.contains("libnvidia-present")
        })
    });
    *IS_INSTALLED
}

/// How a launch of a Steam app can get the stream's environment
struct SteamLaunch {
    /// A running Steam can't inherit it, so the game must start directly
    inherits_environment: bool,
    is_delegated: bool,
    is_proton: bool,
}

/// Starts the game directly instead of through Steam where it can
fn resolve_direct_launch(app: &mut App, policy: &SessionLaunchPolicy) -> SteamLaunch {
    let mut launch = SteamLaunch {
        inherits_environment: false,
        is_delegated: false,
        is_proton: false,
    };
    let Some(id) = steam::parse_u32(&app.steam_id).filter(|id| *id != 0) else {
        error!(
            "Stream-owned launch features cannot activate because the managed Steam app ID is invalid: [{}].",
            app.steam_id
        );
        return launch;
    };
    let is_machine_host = providers::is_machine_host();
    let games = steam::discover(&[]);
    let known = games.iter().find(|game| game.app_id == id);
    let Some(game) = games
        .iter()
        .find(|game| game.app_id == id && game.installed)
    else {
        let reason = if games.is_empty() {
            "the Steam catalog scan returned no games".into()
        } else if known.is_none() {
            format!("the app is absent from the {} scanned games", games.len())
        } else {
            "the app is present but not marked installed".into()
        };
        error!(
            "Stream-owned launch features cannot activate for Steam app {id} because the installed game could not be resolved from Steam metadata: {reason}."
        );
        if is_machine_host {
            // The machine host has no desktop to run the configured command in, and the broker
            // refuses unauthorized ones. Steam in the desktop session launches the app instead.
            app.cmd = steam::get_launch_command(id);
            warn!("Falling back to a Steam client launch in the desktop session for app {id}.");
        }
        return launch;
    };
    launch.is_proton = game.is_proton();
    if is_machine_host {
        let command = steam::get_session_launch_command(id, policy);
        if !command.is_empty() {
            app.cmd = command;
            launch.inherits_environment = true;
            launch.is_delegated = true;
            info!(
                "Delegated direct Steam launch for app {id} to the selected desktop session; no user path or launch option entered the machine host."
            );
        }
    } else {
        let command = steam::get_game_launch_command(game);
        if !command.is_empty() && command != steam::get_launch_command(id) {
            app.cmd = command;
            let working_dir = game.get_working_dir();
            if !working_dir.is_empty() {
                app.working_dir = working_dir;
            }
            launch.inherits_environment = true;
            info!(
                "Resolved direct Steam launch for app {id}; stream-owned environment and inherited Steam Launch Options will be applied to the game process."
            );
        }
    }
    if !launch.inherits_environment {
        error!(
            "Stream-owned launch features cannot activate for Steam app {id} because a safe direct-launch request could not be constructed; the already-running Steam broker cannot inherit their environment."
        );
    }
    launch
}

/// Prepares the app's command and environment for the stream's limiter, Proton and HDR. Adds the
/// variables that belong to the stream to `stream_keys`. Fails with the launch's status.
pub fn prepare_app(
    session: &LaunchSession,
    app: &mut App,
    env: &mut Env,
    stream_keys: &mut HashSet<String>,
) -> Result<(), i32> {
    let settings = settings::get();
    let limiter = &settings.frame_limiter;
    let is_dualsense_compatible = settings.input.proton_dualsense_compatibility;
    let mut set_stream_default = |env: &mut Env, name: &str, value: &str| {
        let current = env.get_mut(name);
        if current.is_empty() {
            *current = value.into();
            stream_keys.insert(name.to_owned());
        }
    };

    let (is_hdr, prefers_sdr_10bit, forces_sdr) = session.get_color_request();
    // RTX HDR needs an SDR source for an HDR stream
    let has_hdr_source =
        is_hdr && !(settings::is_override_enabled("rtx_hdr") && settings.video.rtx_hdr.enabled);
    let color_mode = if has_hdr_source {
        ColorMode::Hdr
    } else if prefers_sdr_10bit {
        ColorMode::Sdr10
    } else {
        ColorMode::Sdr
    };
    let has_wayland_hdr = resolve_wayland_hdr(&settings, color_mode, forces_sdr);
    if is_dualsense_compatible {
        set_stream_default(env, "PROTON_KEEP_SONY_AUDIO_ENDPOINT_VISIBLE", "1");
        set_stream_default(env, "PROTON_SONY_WINDOWS_DEVICE_NAMES", "1");
    }
    if has_wayland_hdr {
        set_stream_default(env, "ENABLE_HDR_WSI", "1");
        info!("Wayland HDR compatibility enabled for application launch.");
        debug!("Wayland HDR compatibility applied ENABLE_HDR_WSI to the launch environment.");
    }

    let uses_lossless_limit = app.lossless_scaling_framegen
        && app
            .frame_generation_provider
            .eq_ignore_ascii_case("lossless-scaling");
    let request: Request = session.get_limiter_request(
        session
            .lossless_scaling_rtss_limit
            .filter(|_| uses_lossless_limit),
    );
    let limit_millihz = request.get_limit(limiter.fps_limit_millihz);
    let millihz = get_enabled_limit(&settings, limit_millihz, request.uses_virtual_display);
    let limit = format_limit(millihz);
    let provider = parse_linux_provider(&limiter.provider.to_str());
    let has_mangohud = spawn::search_path("mangohud").is_some();
    let is_limited = millihz > 0 && (provider.is_proton || has_mangohud);
    let has_overlay = is_limited && provider.has_overlay && has_mangohud;
    let provider_name = match (is_limited, provider.is_proton, has_overlay) {
        (false, ..) => "disabled",
        (true, true, true) => "mangohud-proton",
        (true, true, false) => "proton",
        (true, false, _) => "mangohud",
    };
    let has_smooth_motion = app.frame_generation_enabled
        && normalize_framegen_provider(&app.frame_generation_provider) == "nvidia-smooth-motion";
    // NVIDIA's asynchronous presentation queue conflicts with MangoHud's Vulkan layer. The
    // graphics queue is the documented way around it.
    let uses_graphics_queue = has_smooth_motion && millihz > 0 && !provider.is_proton;

    let mut launch = SteamLaunch {
        inherits_environment: true,
        is_delegated: false,
        is_proton: false,
    };
    if !app.steam_id.is_empty() && (platform().is_gamescope_selected)() {
        launch.inherits_environment = false;
        // The catalog command may start Proton directly, but Steam must manage the game's window,
        // focus and runtime in Gaming Mode
        app.cmd = steam::parse_u32(&app.steam_id)
            .map(steam::get_launch_command)
            .unwrap_or_default();
        if app.cmd.is_empty() {
            error!(
                "Invalid Steam app ID for Gaming Mode launch: [{}].",
                app.steam_id
            );
            return Err(400);
        }
        info!(
            "Gaming Mode: handing Steam app {} to the running Steam client.",
            app.steam_id
        );
        if has_smooth_motion {
            warn!("Smooth Motion cannot be injected through the running Gaming Mode Steam client.");
        }
    } else if !app.steam_id.is_empty()
        && (is_dualsense_compatible || is_limited || has_smooth_motion || is_hdr)
    {
        let shows_mangohud = has_overlay || provider_name == "mangohud";
        launch = resolve_direct_launch(
            app,
            &SessionLaunchPolicy {
                provider: provider_name.into(),
                limit_millihz: if is_limited { millihz } else { 0 },
                preset: if shows_mangohud {
                    get_preset(&settings)
                } else {
                    "custom".into()
                },
                always_show_graph: shows_mangohud && limiter.mangohud_always_show_graph,
                limiter_method: if provider_name == "mangohud" && is_early(&settings) {
                    "early".into()
                } else {
                    "late".into()
                },
                smooth_motion: has_smooth_motion,
                smooth_motion_graphics_queue: uses_graphics_queue,
                hdr: has_hdr_source,
                // The machine host's catalog has no Proton metadata, so the session's helper
                // applies this only if the launch is Proton
                wayland_hdr_compatibility: has_wayland_hdr,
                proton_dualsense_compatibility: is_dualsense_compatible,
                playstation_controller_attached: is_dualsense_compatible
                    && session.has_playstation_gamepad(),
            },
        );
    }
    if launch.is_proton {
        // Native Steam games and other executables don't get Proton's HDR flags
        let is_hdr = if has_hdr_source { "1" } else { "0" };
        set_stream_default(env, "PROTON_ENABLE_HDR", is_hdr);
        set_stream_default(env, "DXVK_HDR", is_hdr);
        if has_wayland_hdr {
            set_stream_default(env, "PROTON_ENABLE_WAYLAND", "1");
            debug!("Wayland HDR compatibility applied Proton/DXVK launch flags.");
        }
    }

    let mut set = |name: &str, value: &str| *env.get_mut(name) = value.into();
    let applies_smooth_motion = has_smooth_motion && launch.inherits_environment;
    let flag = |value: bool| if value { "1" } else { "" };
    set(
        "NVPRESENT_ENABLE_SMOOTH_MOTION",
        flag(applies_smooth_motion),
    );
    set(
        "NVPRESENT_QUEUE_FAMILY",
        flag(applies_smooth_motion && uses_graphics_queue),
    );
    if applies_smooth_motion {
        info!("NVIDIA Smooth Motion enabled for the application launch.");
        if !has_nvidia_present_layer() {
            error!(
                "NVIDIA Smooth Motion was selected, but the VK_LAYER_NV_present implicit Vulkan layer was not found. Install a current NVIDIA Linux driver before launching this app."
            );
        }
    }

    // The environment outlives launches, so an earlier launch's overrides are always replaced
    let shows_mangohud = is_limited && launch.inherits_environment && provider_name != "proton";
    let mangohud_config = if has_overlay {
        mangohud::get_overlay_config(&get_preset(&settings), limiter.mangohud_always_show_graph)
    } else {
        mangohud::get_limit_config(
            &limit,
            &get_preset(&settings),
            limiter.mangohud_always_show_graph,
            is_early(&settings),
        )
    };
    // MANGOHUD enables the implicit Vulkan layer, the preloaded shim covers native OpenGL.
    // MANGOHUD_CONFIG survives Steam's container, MANGOHUD_FPS_LIMIT is for direct launches.
    set("MANGOHUD", flag(shows_mangohud));
    set(
        "MANGOHUD_CONFIG",
        if shows_mangohud { &mangohud_config } else { "" },
    );
    // MangoHud 0.8.4 parses it as an integer: 59.94 would become 59
    let has_whole_limit = shows_mangohud && !has_overlay && millihz.is_multiple_of(1000);
    set(
        "MANGOHUD_FPS_LIMIT",
        if has_whole_limit { &limit } else { "" },
    );
    let preload = env.get_mut("LD_PRELOAD");
    *preload = if shows_mangohud {
        mangohud::add_preload(preload)
    } else {
        mangohud::remove_preload(preload)
    };

    let id = &app.steam_id;
    let write_state = || {
        mangohud::write_app_state(
            id,
            &Limit {
                provider: provider_name,
                millihz,
                preset: &get_preset(&settings),
                always_show_graph: provider_name != "proton" && limiter.mangohud_always_show_graph,
                is_early: is_early(&settings),
            },
        )
    };
    if millihz > 0 && !launch.inherits_environment {
        error!(
            "Linux frame limiter disabled for this launch because the game process cannot inherit its environment."
        );
    } else if millihz > 0 && provider.is_proton {
        if provider.has_overlay && !has_mangohud {
            warn!(
                "MangoHUD + Proton was requested, but mangohud was not found in PATH; continuing with the Proton renderer limiter only."
            );
        }
        let suffix = if has_overlay {
            " with the MangoHUD overlay."
        } else {
            "."
        };
        if id.is_empty() {
            warn!(
                "The Proton DXVK/VKD3D frame limiter requires a managed Steam Proton application."
            );
        } else if launch.is_delegated {
            info!(
                "Proton DXVK/VKD3D frame limiter delegated at {limit} FPS for Steam app {id}{suffix}"
            );
        } else if write_state() {
            info!(
                "Proton DXVK/VKD3D frame limiter ready at {limit} FPS for Steam app {id}{suffix}"
            );
        } else {
            warn!("Could not write the Steam Proton limiter handoff state for app {id}.");
        }
    } else if millihz > 0 && !has_mangohud {
        warn!("MangoHUD frame limiting requested, but mangohud was not found in PATH.");
    } else if millihz > 0 {
        info!("MangoHUD frame limiter enabled at {limit} FPS.");
        if launch.is_delegated {
            info!("Steam MangoHUD handoff delegated for app {id}.");
        } else if !id.is_empty() && write_state() {
            info!(
                "Steam MangoHUD handoff ready for app {id}; the direct game command will apply the stream limit after inherited Steam Launch Options."
            );
        } else if !id.is_empty() {
            warn!("Could not write the Steam MangoHUD handoff state for app {id}.");
        }
    }

    if !id.is_empty() && !launch.is_delegated && (has_wayland_hdr || is_dualsense_compatible) {
        // Steam itself is already running, so without the hook it would start the game with its
        // old environment
        let mut state = lock_state();
        state.application = Some(Policy {
            limit_millihz,
            uses_virtual_display: request.uses_virtual_display,
            color_mode,
            has_wayland_hdr,
        });
        reconcile(&mut state);
        debug!("Global Proton compatibility hook prepared before the running Steam handoff.");
    }
    Ok(())
}
