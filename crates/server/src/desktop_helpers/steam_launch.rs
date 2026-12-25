//! Launches Steam games directly in the desktop session.
//!
//! The session broker enters the selected desktop UID before executing this helper. User-owned
//! Steam metadata is therefore never parsed by the capability-bearing machine host or broker.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, mem};

use linux_helpers::capabilities::set_no_new_privileges;
use linux_helpers::process::{describe_error, execute, get_execute_failure_code, print_error};
use serde::Deserialize;

use super::get_arguments;
use crate::mangohud;
use crate::providers::generic;
use crate::steam::{self, SessionLaunchPolicy, parse_u32};
use crate::tracker::session::{describe_big_picture_baseline, stop_big_picture};

fn log(priority: libc::c_int, message: &str) {
    if let Ok(message) = CString::new(message) {
        unsafe { libc::syslog(priority, c"%s".as_ptr(), message.as_ptr()) };
    }
}

/// The session broker discards this helper's stderr, so mirror every diagnostic into the journal
/// where `journalctl -t vibeshine-steam-launch` can find it
fn report(priority: libc::c_int, message: &str) {
    print_error(format!("vibeshine-steam-launch: {message}\n").as_bytes());
    log(priority, message);
}

/// Parsing the user's Steam metadata may take only so much memory and time
fn with_metadata_limits<T>(run: impl FnOnce() -> T) -> Option<T> {
    let mut original: libc::rlimit = unsafe { mem::zeroed() };
    if unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut original) } != 0 {
        return None;
    }
    let limited = libc::rlimit {
        rlim_cur: original.rlim_cur.min(512 * 1024 * 1024),
        ..original
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limited) } != 0 {
        return None;
    }
    unsafe { libc::alarm(10) };
    let result = run();
    unsafe {
        libc::alarm(0);
        libc::setrlimit(libc::RLIMIT_AS, &original);
    }
    Some(result)
}

fn is_safe_value(value: &OsStr, maximum: usize) -> bool {
    value.len() <= maximum && !value.as_bytes().iter().any(u8::is_ascii_control)
}

/// Whether the environment has been replaced by what the user's session needs
fn install_clean_environment() -> bool {
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    if uid == 0 || gid == 0 || unsafe { libc::geteuid() != uid || libc::getegid() != gid } {
        return false;
    }
    let Some(account) = (unsafe { libc::getpwuid(uid).as_ref() }) else {
        return false;
    };
    if account.pw_name.is_null() || account.pw_dir.is_null() {
        return false;
    }
    let read = |text| OsString::from_vec(unsafe { CStr::from_ptr(text) }.to_bytes().to_vec());
    let (user, home) = (read(account.pw_name), read(account.pw_dir));
    let runtime = format!("/run/user/{uid}");
    let is_private_runtime = fs::symlink_metadata(&runtime).is_ok_and(|status| {
        status.is_dir() && status.uid() == uid && status.mode() & 0o777 == 0o700
    });
    let (display, xauthority) = (env::var_os("DISPLAY"), env::var_os("XAUTHORITY"));
    let Some(wayland) = env::var_os("WAYLAND_DISPLAY") else {
        return false;
    };
    if !home.as_bytes().starts_with(b"/")
        || !is_safe_value(&user, 64)
        || !is_safe_value(&home, 4095)
        || !is_private_runtime
        || !is_safe_value(&wayland, 79)
        || display
            .as_ref()
            .is_some_and(|value| !is_safe_value(value, 79))
        || xauthority
            .as_ref()
            .is_some_and(|value| !is_safe_value(value, 4095) || !value.as_bytes().starts_with(b"/"))
    {
        return false;
    }

    let mut bus = OsString::from("unix:path=");
    bus.push(&runtime);
    bus.push("/bus");
    let variables = [
        ("USER", user.clone()),
        ("LOGNAME", user),
        ("PATH", "/usr/local/bin:/usr/bin:/bin".into()),
        ("LANG", "C.UTF-8".into()),
        ("SHELL", "/bin/sh".into()),
        ("XDG_CONFIG_HOME", Path::new(&home).join(".config").into()),
        (
            "XDG_DATA_HOME",
            Path::new(&home).join(".local/share").into(),
        ),
        ("HOME", home),
        ("XDG_RUNTIME_DIR", runtime.clone().into()),
        ("PIPEWIRE_RUNTIME_DIR", runtime.into()),
        ("DBUS_SESSION_BUS_ADDRESS", bus),
        ("XDG_SESSION_TYPE", "wayland".into()),
        ("WAYLAND_DISPLAY", wayland),
    ];
    let optional = [("DISPLAY", display), ("XAUTHORITY", xauthority)]
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)));
    // SAFETY: there is no other thread
    unsafe {
        if libc::clearenv() != 0 {
            return false;
        }
        for (name, value) in variables.into_iter().chain(optional) {
            env::set_var(name, value);
        }
    }
    true
}

fn parse_flag(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// Of the arguments after the first, which both kinds of launches have
fn parse_policy(arguments: &[&str], hdr: bool, has_gamepad: bool) -> Option<SessionLaunchPolicy> {
    let policy = SessionLaunchPolicy {
        provider: arguments[0].into(),
        limit_millihz: parse_u32(arguments[1])?,
        preset: arguments[2].into(),
        always_show_graph: parse_flag(arguments[3])?,
        limiter_method: arguments[4].into(),
        smooth_motion: parse_flag(arguments[5])?,
        smooth_motion_graphics_queue: parse_flag(arguments[6])?,
        hdr,
        wayland_hdr_compatibility: parse_flag(arguments[8])?,
        proton_dualsense_compatibility: parse_flag(arguments[9])?,
        playstation_controller_attached: has_gamepad,
    };
    if policy.wayland_hdr_compatibility && !policy.hdr {
        return None;
    }
    Some(policy)
}

/// Steam records its client PID in ~/.steam/steam.pid and opens ~/.steam/steam.pipe once it
/// accepts commands. A stale pid file is the normal state after the client crashed or the machine
/// slept.
fn is_steam_client_running(state: &Path) -> bool {
    let Some(pid) = fs::read_to_string(state.join("steam.pid"))
        .ok()
        .and_then(|text| parse_u32(text.split_ascii_whitespace().next()?))
        .filter(|pid| *pid != 0)
    else {
        return false;
    };
    let is_alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    is_alive
        && fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|command| command.windows(5).any(|text| text == b"steam"))
}

fn create_bounded_command(program: &str, seconds: libc::c_uint) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).stderr(Stdio::null());
    unsafe {
        command.pre_exec(move || {
            libc::alarm(seconds);
            Ok(())
        });
    }
    command
}

/// Proton runs games "alongside Steam" through this session-bus service, which the client
/// registers only once it has finished bootstrapping. A stale steam.pipe left by a crashed client
/// must not count as ready.
fn is_steam_client_ready(state: &Path) -> bool {
    is_steam_client_running(state)
        && create_bounded_command("/usr/bin/busctl", 10)
            .args(["--user", "--no-pager", "--no-legend", "list"])
            .output()
            .is_ok_and(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .contains("com.steampowered.PressureVessel.LaunchAlongsideSteam")
            })
}

/// Start the client in its own transient user unit. Launching it from this process would place it
/// in the game's unit, and systemd kills that whole control group the moment the game exits,
/// taking Steam down with it.
fn start_steam_client() -> bool {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut command = create_bounded_command("/usr/bin/systemd-run", 15);
    command
        .stdout(Stdio::null())
        .args(["--user", "--quiet", "--collect"])
        .arg(format!("--unit=vibeshine-steam-client-{}", time.as_secs()))
        .args([
            "--description=Steam client started by Vibeshine",
            "--property=KillMode=process",
        ]);
    for name in [
        "HOME",
        "USER",
        "LOGNAME",
        "PATH",
        "LANG",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_SESSION_TYPE",
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XAUTHORITY",
    ] {
        if let Some(value) = env::var_os(name) {
            let mut argument = OsString::from(format!("--setenv={name}="));
            argument.push(value);
            command.arg(argument);
        }
    }
    command
        .args(["/usr/bin/steam", "-silent"])
        .status()
        .is_ok_and(|status| status.success())
}

/// The milliseconds until it is ready, None if it takes longer
fn wait_until(is_ready: impl Fn() -> bool, interval: u64, timeout: u64) -> Option<u64> {
    (1..=timeout / interval)
        .map(|count| count * interval)
        .find(|_| {
            sleep(Duration::from_millis(interval));
            is_ready()
        })
}

/// Proton titles need a live Steam client for Steamworks; without one the game exits within
/// seconds and nothing explains why. Bring the client up first and give it a bounded time to
/// become ready.
fn ensure_steam_client() {
    let Some(state) = env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".steam"))
    else {
        return;
    };
    if is_steam_client_ready(&state) {
        return;
    }
    if is_steam_client_running(&state) {
        report(
            libc::LOG_INFO,
            "Steam client is starting; waiting for it to accept commands",
        );
    } else {
        report(
            libc::LOG_WARNING,
            "Steam client is not running; starting it before the direct launch",
        );
        if !start_steam_client() {
            report(
                libc::LOG_ERR,
                "could not start the Steam client; launching anyway",
            );
            return;
        }
    }
    if let Some(waited) = wait_until(|| is_steam_client_ready(&state), 500, 90000) {
        report(
            libc::LOG_INFO,
            &format!("Steam client is ready after {waited} ms"),
        );
        sleep(Duration::from_secs(2));
    } else {
        report(
            libc::LOG_WARNING,
            "Steam client did not signal readiness within 90 s; launching anyway",
        );
    }
}

/// With its sound card, which appears after the device
fn is_virtual_dualsense_ready() -> bool {
    let list = |directory: &Path| {
        fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                (
                    entry.path(),
                    entry.file_name().to_string_lossy().into_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let devices = list(Path::new("/sys/bus/usb/devices"));
    let has_id = |device: &Path, file, id| {
        fs::read_to_string(device.join(file)).is_ok_and(|text| text.trim() == id)
    };
    devices.iter().any(|(device, name)| {
        fs::canonicalize(device).is_ok_and(|path| {
            path.to_string_lossy()
                .contains("/devices/platform/vibeshine_ds5_hcd.")
        }) && has_id(device, "idVendor", "054c")
            && has_id(device, "idProduct", "0ce6")
            && devices
                .iter()
                .filter(|(_, interface)| interface.starts_with(&format!("{name}:")))
                .flat_map(|(interface, _)| list(&interface.join("sound")))
                .flat_map(|(card, _)| list(&card))
                .any(|(_, pcm)| pcm.starts_with("pcm") && pcm.ends_with('p'))
    })
}

fn wait_for_virtual_dualsense() {
    if is_virtual_dualsense_ready() {
        return;
    }
    report(
        libc::LOG_INFO,
        "PlayStation controller attached; waiting for the virtual DualSense before Proton launch",
    );
    if let Some(waited) = wait_until(is_virtual_dualsense_ready, 25, 2000) {
        report(
            libc::LOG_INFO,
            &format!("Virtual DualSense ready after {waited} ms"),
        );
    } else {
        report(
            libc::LOG_WARNING,
            "Virtual DualSense did not enumerate within 2 s; launching anyway",
        );
    }
}

fn limit_globally(arguments: &[&str]) -> i32 {
    if set_no_new_privileges().is_err() || !install_clean_environment() {
        return 126;
    }
    let Some(roots) = with_metadata_limits(|| {
        let games = steam::discover(&[]);
        let paths = games
            .iter()
            .flat_map(|game| [generic(&game.library_path), generic(&game.proton_path)])
            .filter(|path| !path.is_empty());
        steam::get_default_library_roots()
            .iter()
            .map(|root| generic(root))
            .chain(paths)
            .collect::<BTreeSet<_>>()
    }) else {
        return 126;
    };
    let command: Vec<CString> = [
        "/usr/bin/python3",
        "-I",
        "/usr/libexec/vibeshine/vibeshine-global-limiter.py",
    ]
    .into_iter()
    .chain(arguments[..5].iter().copied())
    .chain(arguments[7..].iter().copied())
    .chain(roots.iter().map(String::as_str))
    .filter_map(|argument| CString::new(argument).ok())
    .collect();
    execute(&command[0], &command);
    report(
        libc::LOG_ERR,
        "could not execute the global Proton limiter helper",
    );
    126
}

fn launch(app_id: u32, policy: &SessionLaunchPolicy) -> i32 {
    let fail = |message| {
        report(libc::LOG_ERR, message);
        1
    };
    if set_no_new_privileges().is_err() || !install_clean_environment() {
        fail("unsafe desktop execution context");
        return 126;
    }
    let Some((has_roots, game)) = with_metadata_limits(|| {
        let game = steam::discover(&[])
            .into_iter()
            .find(|game| game.app_id == app_id && game.installed)
            .map(|game| (steam::get_game_launch_command(&game), game.is_proton()));
        (!steam::get_default_library_roots().is_empty(), game)
    }) else {
        fail("could not bound metadata parsing");
        return 126;
    };
    if !has_roots {
        return fail("Steam installation is unavailable");
    }
    let Some((command, is_proton)) = game else {
        return fail("requested AppID is not installed");
    };
    let Ok(shell_command) = CString::new(command.as_str()) else {
        return fail("direct launch metadata is incomplete");
    };
    if command.is_empty() || command == steam::get_launch_command(app_id) {
        return fail("direct launch metadata is incomplete");
    }

    if policy.provider == "disabled" {
        mangohud::remove_session_state(app_id);
    } else {
        let limit = mangohud::Limit {
            provider: &policy.provider,
            millihz: policy.limit_millihz,
            preset: &policy.preset,
            always_show_graph: policy.always_show_graph,
            is_early: policy.limiter_method == "early",
        };
        if mangohud::write_session_state(app_id, &limit).is_err() {
            return fail("could not create limiter state");
        }
    }

    let uses_wayland_hdr = policy.wayland_hdr_compatibility && is_proton;
    let is_dualsense_compatible = policy.proton_dualsense_compatibility && is_proton;
    let get_flag = |is_set, unset| if is_set { "1" } else { unset };
    let variables = [
        (
            "NVPRESENT_ENABLE_SMOOTH_MOTION",
            get_flag(policy.smooth_motion, ""),
        ),
        (
            "NVPRESENT_QUEUE_FAMILY",
            get_flag(policy.smooth_motion_graphics_queue, ""),
        ),
        ("PROTON_ENABLE_HDR", get_flag(policy.hdr, "0")),
        ("DXVK_HDR", get_flag(policy.hdr, "0")),
    ];
    let hdr_variables = [("ENABLE_HDR_WSI", "1"), ("PROTON_ENABLE_WAYLAND", "1")];
    let dualsense_variables = [
        ("PROTON_KEEP_SONY_AUDIO_ENDPOINT_VISIBLE", "1"),
        ("PROTON_SONY_WINDOWS_DEVICE_NAMES", "1"),
    ];
    for (name, value) in variables
        .into_iter()
        .chain(hdr_variables.into_iter().filter(|_| uses_wayland_hdr))
        .chain(
            dualsense_variables
                .into_iter()
                .filter(|_| is_dualsense_compatible),
        )
    {
        // SAFETY: there is no other thread
        unsafe { env::set_var(name, value) };
    }
    if uses_wayland_hdr {
        report(
            libc::LOG_INFO,
            "Wayland HDR compatibility enabled for direct Proton launch",
        );
    }

    ensure_steam_client();
    if is_dualsense_compatible && policy.playstation_controller_attached {
        wait_for_virtual_dualsense();
    }

    // Steam Launch Options are user-authored shell expressions. They are interpreted only here,
    // after irreversible transition to that same UID.
    let error = execute(c"/bin/sh", &[c"sh", c"-c", &shell_command]);
    fail(&format!("exec failed: {}", describe_error(&error)));
    get_execute_failure_code(&error)
}

fn lock_big_picture_state(path: &Path) -> io::Result<File> {
    let state = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    state.set_permissions(Permissions::from_mode(0o600))?;
    let status = state.metadata()?;
    if !status.is_file()
        || status.uid() != unsafe { libc::getuid() }
        || status.mode() & 0o777 != 0o600
        || status.nlink() != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    state.try_lock()?;
    Ok(state)
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct BigPictureSettings {
    #[serde(default = "enable")]
    close_games: bool,
}

fn enable() -> bool {
    true
}

const MAX_BASELINE_SIZE: u64 = 4 * 1024 * 1024;

fn save_baseline(state: &mut File) -> Result<(), String> {
    // Invalidate a previous session even if configuration or sampling fails.
    state.set_len(0).map_err(|_| "cannot reset baseline")?;
    let settings = env::var_os("XDG_CONFIG_HOME")
        .and_then(|home| fs::read(Path::new(&home).join("vibeshine/steam-big-picture.json")).ok())
        .map(|text| serde_json::from_slice::<BigPictureSettings>(&text))
        .transpose()
        .map_err(|error| error.to_string())?;
    if settings.is_some_and(|settings| !settings.close_games) {
        return Ok(());
    }
    let baseline = describe_big_picture_baseline().ok_or("baseline unavailable")?;
    if baseline.len() as u64 > MAX_BASELINE_SIZE || state.write_all(baseline.as_bytes()).is_err() {
        return Err("cannot write baseline".into());
    }
    Ok(())
}

fn stop_games(state: &mut File) -> Result<(), String> {
    // Consume once before signalling; repeated Quit requests cannot reuse
    // a baseline to claim a later game. Missing state means close UI only.
    let size = state.metadata().map_or(0, |status| status.len());
    let mut baseline = Vec::new();
    if size <= MAX_BASELINE_SIZE && state.take(size).read_to_end(&mut baseline).is_err() {
        baseline.clear();
    }
    state.set_len(0).map_err(|_| "cannot consume baseline")?;
    if baseline.is_empty() {
        return Ok(());
    }
    let stopped = stop_big_picture(&baseline).ok_or("invalid baseline")?;
    log(
        libc::LOG_INFO,
        &format!(
            "Big Picture game cleanup: TERM={} KILL={} skipped={} complete={}",
            stopped.terminate_sent,
            stopped.kill_sent,
            stopped.skipped,
            if stopped.is_complete { "yes" } else { "no" }
        ),
    );
    Ok(())
}

/// Runs as the selected desktop user. The machine host cannot inspect or signal that user's
/// games, and must never parse this user-owned state.
fn hand_over_big_picture(uri: &str) -> i32 {
    let is_clean = install_clean_environment();
    if !is_clean {
        log(
            libc::LOG_WARNING,
            "Big Picture environment sanitization failed; handing off to Steam without cleanup state",
        );
    }
    let is_opening = uri == "steam://open/bigpicture";
    // The URI is delivered to an already-running client. Start that client in
    // its own user unit first, or a cold host never reaches Big Picture.
    if is_opening {
        ensure_steam_client();
    }

    let mut state = None;
    if is_clean && let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
        state =
            lock_big_picture_state(&Path::new(&runtime).join("vibeshine-big-picture.json")).ok();
        if state.is_none() {
            log(
                libc::LOG_WARNING,
                "Big Picture game cleanup unavailable: cannot lock session state",
            );
        }
    }
    if let Some(state) = &mut state {
        let result = if is_opening {
            save_baseline(state)
        } else {
            stop_games(state)
        };
        if let Err(error) = result {
            let _ = state.set_len(0);
            log(
                libc::LOG_WARNING,
                &format!("Big Picture game cleanup unavailable: {error}"),
            );
        }
    }
    // Keep the lock until the fixed Steam handoff replaces this process.
    // Ordinary stream disconnects never execute the app's undo command.
    let uri = CString::new(uri).unwrap();
    execute(c"/usr/bin/steam", &[c"/usr/bin/steam", &uri]);
    if let Some(state) = state {
        let _ = state.set_len(0);
    }
    126
}

fn run_command(arguments: &[&str]) -> Option<i32> {
    match arguments {
        [
            "--big-picture",
            uri @ ("steam://open/bigpicture" | "steam://close/bigpicture"),
        ] => Some(hand_over_big_picture(uri)),
        ["--global", arguments @ ..] if arguments.len() == 10 => {
            if !matches!(arguments[7], "sdr" | "sdr10" | "hdr") {
                return None;
            }
            let mut policy = parse_policy(arguments, arguments[7] == "hdr", false)?;
            // A policy must have a feature, but a global one for SDR needs the hook even when no
            // limiter is active
            policy.hdr = true;
            steam::is_valid_session_launch_policy(&policy).then(|| limit_globally(arguments))
        }
        [app_id, arguments @ ..] if arguments.len() == 11 => {
            let app_id = parse_u32(app_id).filter(|id| *id != 0)?;
            let (hdr, has_gamepad) = (parse_flag(arguments[7])?, parse_flag(arguments[10])?);
            let policy = parse_policy(arguments, hdr, has_gamepad)?;
            steam::is_valid_session_launch_policy(&policy).then(|| launch(app_id, &policy))
        }
        _ => None,
    }
}

pub fn run() -> i32 {
    unsafe {
        libc::openlog(
            c"vibeshine-steam-launch".as_ptr(),
            libc::LOG_PID,
            libc::LOG_USER,
        );
    }
    let arguments = get_arguments();
    let arguments: Vec<&str> = arguments.iter().skip(1).map(String::as_str).collect();
    run_command(&arguments).unwrap_or_else(|| {
        print_error(
            b"usage: vibeshine-steam-launch APPID PROVIDER LIMIT_MILLIHZ PRESET GRAPH METHOD SMOOTH QUEUE HDR WAYLAND_HDR_COMPATIBILITY DUALSENSE_COMPATIBILITY\n       vibeshine-steam-launch --global PROVIDER LIMIT_MILLIHZ PRESET GRAPH METHOD 0 0 COLOR_MODE WAYLAND_HDR_COMPATIBILITY DUALSENSE_COMPATIBILITY\n",
        );
        2
    })
}
