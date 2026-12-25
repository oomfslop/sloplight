//! The server's process: the command line, startup, waiting for the shutdown and the teardown

#[cfg(unix)]
mod signals;
#[cfg(windows)]
mod windows;

use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::{env, fs, panic};

use log::{LevelFilter, error, info, warn};

use crate::build_info::{self, COMMIT, NAME, VERSION};
use crate::rtsp::launches;
use crate::session::{abort_after_panic, run_shared, spawn_shared};
use crate::settings::Launch;
use crate::shutdown::{self, log_fatal, set_phase};
use crate::{
    auth, config, history, host_stats, input, process, recovery, servers, settings, state, steam,
    stream, tray, video,
};
#[cfg(target_os = "linux")]
use crate::{linux_capture::capability, linux_display, lutris, maintenance};

const HELP: &str = "    Any configurable option can be overwritten with: \"name=value\"

    Note: The configuration will be created if it doesn't exist.

    --help                    | print help
    --creds username password | set user credentials for the Web manager
    --pairing-recovery inspect INPUT | inspect copied pairing state without starting the host
    --pairing-recovery prepare INPUT --expect-snapshot TOKEN --keep UUID [...] --output NEW_DIRECTORY
    --auxiliary-recovery inspect INPUT | inspect zero-filled auxiliary snapshots without starting the host
    --auxiliary-recovery prepare-reset INPUT --expect-snapshot TOKEN --accept-token-and-metadata-loss --confirm-separate-auxiliary-state --output NEW_DIRECTORY
    --version                 | print the version of Vibeshine

    flags
        -0 | Read PIN from stdin
        -1 | Do not load previously saved state and do retain any state after shutdown
           | Effectively starting as if for the first time without overwriting any pairings with your devices
        -2 | Force replacement of headers in video stream
        -p | Enable/Disable UPnP
";

/// Nothing limits how long a teardown takes that a panic started
fn abort_teardown_after_panic() {
    if thread::panicking() {
        abort_after_panic("main");
    }
}

struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        abort_teardown_after_panic();
        self.0();
    }
}

/// Drops the value a thread returns once it did
struct Background<T>(Option<JoinHandle<T>>);

impl<T: Send + 'static> Background<T> {
    fn start(name: &'static str, run: fn() -> T) -> Self {
        Self(Some(spawn_shared(name, run)))
    }
}

impl<T> Drop for Background<T> {
    fn drop(&mut self) {
        abort_teardown_after_panic();
        let _ = self.0.take().map(JoinHandle::join);
    }
}

fn print_help() {
    #[cfg(target_os = "linux")]
    maintenance::print_help();
    let name = env::args_os().next().unwrap_or_default();
    println!(
        "Usage: {} [options] [/path/to/configuration_file] [--cmd]\n{HELP}",
        name.display()
    );
}

/// Returns the exit code
fn run_command(name: &str, arguments: &[String]) -> i32 {
    match (name, arguments) {
        ("creds", [username, password, ..]) if username != "help" && password != "help" => {
            let _lock = state::lock();
            if auth::save_credentials(username, password) {
                0
            } else {
                -1
            }
        }
        ("creds" | "help", _) => {
            print_help();
            0
        }
        // The log has it already
        ("version", _) => 0,
        #[cfg(windows)]
        ("restore-nvprefs-undo", _) => {
            crate::nvprefs::restore_undo();
            0
        }
        _ => {
            log_fatal(&format!("Unknown command: {name}"));
            info!("Possible commands:");
            info!("\tcreds");
            info!("\thelp");
            #[cfg(windows)]
            info!("\trestore-nvprefs-undo");
            info!("\tversion");
            7
        }
    }
}

/// In its own directory, so that the database's hardening never touches the config directory
/// with the credentials and pairing state
fn start_history() {
    let file_state = PathBuf::from(settings::get().nvhttp.file_state.to_str());
    let config = file_state.parent().unwrap_or(Path::new(""));
    let database = config.join("session_history/session_history.db");
    // The first versions with a history had it in the config directory
    let old_database = config.join("session_history.db");
    let migrate = |suffix: &str| {
        let [from, to] = [&old_database, &database].map(|path| {
            let mut path = path.clone().into_os_string();
            path.push(suffix);
            PathBuf::from(path)
        });
        if !from.exists() || to.exists() {
            return false;
        }
        let directory = to.parent().unwrap();
        if let Err(e) = fs::create_dir_all(directory) {
            warn!(
                "session_history: failed to create isolated history directory {}: {e}",
                directory.display()
            );
            return false;
        }
        fs::rename(&from, &to)
            .inspect_err(|e| {
                warn!(
                    "session_history: failed to move legacy database file {} to {}: {e}",
                    from.display(),
                    to.display()
                );
            })
            .is_ok()
    };
    if migrate("") {
        migrate("-wal");
        migrate("-shm");
    }
    history::init(database);
}

/// Runs the server until it's told to stop. Returns the exit code.
pub fn run_server() -> i32 {
    run_shared("main", run)
}

fn run() -> i32 {
    // A write to a connection that the peer closed raises it
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let arguments: Vec<_> = env::args_os().skip(1).collect();

    #[cfg(target_os = "linux")]
    {
        // Maintenance never enters host initialization. In particular, sudo must
        // reach the root-owned administrative helper before the host-only capability
        // policy rejects a root process. No configuration or logging is parsed here.
        if let Some(code) = maintenance::run(&arguments) {
            return code;
        }
        if let Err(e) = capability::sanitize_at_startup() {
            eprintln!("Vibeshine: failed to sanitize Linux startup capabilities: {e}");
            return 1;
        }
    }
    #[cfg(unix)]
    let signals = match signals::block() {
        Ok(signals) => signals,
        Err(e) => {
            eprintln!("Vibeshine: failed to block termination signals: {e}");
            return 1;
        }
    };
    let is_machine_host = cfg!(target_os = "linux")
        && env::var_os("VIBESHINE_MACHINE_HOST").is_some_and(|value| value == "1");

    // Staged packages must report their version before assets or a user profile
    // exist. Keep this query independent of configuration and host startup.
    if arguments.len() == 1 && arguments[0] == "--version" {
        println!("{NAME} version: {VERSION} commit: {COMMIT}");
        return 0;
    }

    #[cfg(feature = "steamos")]
    {
        // Resolve assets from the executable's release, including launches outside
        // the wrapper and upgrades which switch the "current" symlink underneath us.
        let entered = env::current_exe().and_then(|executable| {
            let bundle = executable.parent().and_then(Path::parent);
            env::set_current_dir(bundle.unwrap_or(Path::new("/")))
        });
        if let Err(e) = entered {
            eprintln!("Vibeshine: cannot resolve SteamOS bundle: {e}");
            return 1;
        }
    }

    #[cfg(windows)]
    {
        windows::restrict_dll_search();
        // Launched as the signed-in user by the host's clipboard sync
        if let [flag, max_bytes] = &arguments[..]
            && flag == "--clipboard-read"
        {
            let max_bytes = max_bytes.to_str().and_then(|bytes| bytes.parse().ok());
            return crate::clipboard::run_reader(max_bytes.unwrap_or(0));
        }
    }

    // Explicit snapshot copies only: recover without parsing the host profile,
    // repairing its ACLs, initializing logging or changing driver preferences.
    if let Some(code) = recovery::run() {
        return code;
    }

    if log::set_logger(&crate::Logger).is_ok() {
        log::set_max_level(LevelFilter::Trace);
        panic::set_hook(Box::new(|info| error!("{info}")));
    }

    let (launch, result) = settings::init(&arguments);
    if launch == Launch::Help {
        print_help();
        return 0;
    }
    if let Err(e) = result {
        log_fatal(&format!("Failed to apply config: {e}"));
        // Without administrator rights and before the config folder exists, the service that the
        // shortcut starts applies it instead
        #[cfg(windows)]
        if launch != Launch::Shortcut {
            windows::warn_about_manual_launch();
            return 0;
        }
        #[cfg(not(windows))]
        return 0;
    }
    #[cfg(windows)]
    match launch {
        // The shortcut's relaunch as administrator
        Launch::ShortcutAdmin => {
            windows::start_service();
            return 0;
        }
        Launch::Shortcut => {
            windows::open_ui();
            return 0;
        }
        _ => {}
    }

    let sunshine = settings::get().sunshine;
    server_log::init(
        sunshine.min_log_level,
        Path::new(&sunshine.log_file.to_str()),
    );
    let _log = OnDrop(server_log::stop);
    // Maintenance commands and early returns restore the global profile too
    #[cfg(windows)]
    let nvprefs = OnDrop(crate::nvprefs::shut_down);
    #[cfg(windows)]
    windows::set_app_user_model_id();
    video::ffmpeg::log::init(sunshine.min_log_level);

    info!("{NAME} version: {VERSION} commit: {COMMIT}");
    #[cfg(windows)]
    crate::win::log_version();
    if build_info::is_prerelease() {
        info!("Prerelease build detected; default min_log_level is debug unless overridden.");
    }
    info!("Effective min_log_level={}", sunshine.min_log_level);
    info!("Package Publisher: {}", build_info::PUBLISHER_NAME);
    info!("Publisher Website: {}", build_info::PUBLISHER_WEBSITE);
    info!("Get support: {}", build_info::PUBLISHER_ISSUE_URL);
    config::log_settings();

    #[cfg(windows)]
    {
        state::repair_permissions(&sunshine.config_file.to_str());
        crate::nvcp::restore_left_overrides_at_startup();
        crate::rtss::audit_pending_recovery();
    }

    if let Launch::Command { name, arguments } = launch {
        return run_command(&name, &arguments);
    }

    let _deadline = shutdown::Deadline::new(is_machine_host);
    #[cfg(unix)]
    let signals = match signals::Monitor::start(signals, is_machine_host) {
        Ok(monitor) => monitor,
        Err(e) => {
            error!("Unable to create the termination signal monitor: {e}");
            return 1;
        }
    };
    #[cfg(windows)]
    let session_monitor = {
        // If the system has a GPU for them
        crate::nvprefs::apply();
        crate::session_monitor::start();
        OnDrop(|| {
            // Early returns get here too, and the message loop could hang
            shutdown::start_teardown();
            set_phase("session-monitor-stop");
            crate::session_monitor::stop();
        })
    };

    if sunshine.system_tray {
        tray::start();
    }
    #[cfg(windows)]
    let tray = OnDrop(|| {
        shutdown::start_teardown();
        tray::stop();
    });
    #[cfg(windows)]
    windows::handle_signals();

    process::refresh();

    // If any of the following fail, we log an error and continue event though sunshine will not function correctly.
    // This allows access to the UI to fix configuration problems or view the logs.

    #[cfg(windows)]
    let _audio = OnDrop(crate::audio::stop_restore);
    #[cfg(windows)]
    let platform = windows::Platform::start();
    #[cfg(unix)]
    let platform = crate::platform::init().then_some(());
    if platform.is_none() {
        error!("Platform failed to initialize");
    }

    #[cfg(windows)]
    let restore_observer = {
        crate::dhhost::start_observer();
        OnDrop(crate::dhhost::stop_observer)
    };
    #[cfg(target_os = "linux")]
    linux_display::initialize();
    #[cfg(target_os = "linux")]
    let _displays = OnDrop(|| {
        if is_machine_host {
            linux_display::request_shutdown_preserve();
        } else {
            linux_display::revert();
        }
        linux_display::shutdown_restore_worker(!is_machine_host);
    });

    // Steam's catalog can change while the server is running
    steam::start_auto_sync();
    let steam = OnDrop(|| steam::AUTO_SYNC.stop());
    #[cfg(target_os = "linux")]
    let lutris = {
        lutris::start_auto_sync();
        OnDrop(|| lutris::AUTO_SYNC.stop())
    };

    #[cfg(windows)]
    crate::vulkan_hdr_layer::reconcile();

    host_stats::start();
    let _host_stats = OnDrop(host_stats::stop);
    if shutdown::is_requested() {
        return shutdown::get_exit_code();
    }

    process::start();
    let _process = OnDrop(process::stop);
    if shutdown::is_requested() {
        return shutdown::get_exit_code();
    }

    stream::init();
    input::start();
    let input = OnDrop(input::stop);
    start_history();
    let history = OnDrop(history::shut_down);

    if !servers::init() {
        log_fatal("HTTP interface failed to initialize");
        #[cfg(windows)]
        windows::warn_about_manual_launch();
        return -1;
    }
    let web_ui = spawn_shared("confighttp", servers::run_web_ui);

    // Produce the capability cache before discovery can advertise the service
    // or GameStream discovery/launch can observe it. The config UI remains
    // available while the bounded synthetic probe runs.
    #[cfg(windows)]
    let is_probed = video::probe_at_startup();
    #[cfg(not(windows))]
    if !video::has_successful_probe() && !video::probe_encoders() {
        error!("Failed to probe encoders during startup.");
    }
    if shutdown::is_requested() {
        let _ = web_ui.join();
        return shutdown::get_exit_code();
    }

    let _publication = Background::start("mdns", servers::publish);
    let _port_mapper = Background::start("map_ports", servers::map_ports);
    #[cfg(windows)]
    // Windows a previous run left on a desk display that is gone now
    spawn_shared("rescue_windows", crate::desk::rescue_stranded_windows);
    let gamestream = spawn_shared("nvhttp", move || servers::run_gamestream(is_machine_host));
    let rtsp = spawn_shared("rtsp", || {
        if !launches::run() {
            shutdown::request();
        }
    });

    #[cfg(windows)]
    {
        // Stale-display cleanup is separate from encoder validation and therefore
        // runs only after the network listeners are available.
        if is_probed {
            crate::virtual_display::clean_up_at_startup();
        } else {
            warn!(
                "Startup stale-display cleanup skipped because encoder validation did not produce a successful cache."
            );
        }
        const DEFAULT_PORT: u16 = 47989;
        if sunshine.port == DEFAULT_PORT && windows::is_gamestream_enabled() {
            log_fatal(
                "GameStream is still enabled in GeForce Experience! This *will* cause streaming problems with Sunshine!",
            );
            log_fatal(
                "Disable GameStream on the SHIELD tab in GeForce Experience or change the Port setting through the Sunshine configuration API.",
            );
        }
    }

    set_phase("waiting-for-shutdown-event");
    shutdown::wait();
    #[cfg(target_os = "linux")]
    if is_machine_host {
        set_phase("linux-private-display-preserve");
        linux_display::request_shutdown_preserve();
    }
    #[cfg(unix)]
    {
        set_phase("termination-signal-monitor-stop");
        drop(signals);
    }
    shutdown::start_teardown();

    #[cfg(windows)]
    {
        drop(session_monitor);
        // Stop the owned lock-screen virtual-output worker before recovery workers
        // can publish more overrides. Both use configuration and the display helper,
        // which remain live until these joins complete.
        set_phase("deferred-virtual-output-shutdown");
        settings::output_worker::stop();
        set_phase("orphan-recovery-monitor-shutdown");
        drop(restore_observer);
        set_phase("virtual-display-recovery-shutdown");
        crate::virtual_display::stop_recovery();
        set_phase("deferred-virtual-output-worker-join");
        settings::output_worker::join();
        set_phase("virtual-display-recovery-monitor-join");
        crate::virtual_display::join_recovery();
    }

    set_phase("http-thread-join");
    let _ = gamestream.join();
    set_phase("config-thread-join");
    let _ = web_ui.join();
    set_phase("rtsp-thread-join");
    let _ = rtsp.join();

    #[cfg(target_os = "linux")]
    {
        set_phase("lutris-autosync-stop");
        drop(lutris);
    }
    set_phase("steam-autosync-stop");
    drop(steam);

    #[cfg(windows)]
    {
        // Full process shutdown cannot leave the paused-session watchdog running.
        // If it survives past main(), CRT teardown can fast-fail while the helper
        // watchdog thread is still unwinding.
        set_phase("display-helper-watchdog-stop");
        crate::dhhost::stop_watchdog(true);
        // The virtual display watchdog thread also lives in static storage.
        // Ensure it is joined before CRT on-exit handlers destroy the thread object.
        set_phase("virtual-display-device-close");
        crate::virtual_display::close();
    }

    set_phase("input-stop");
    drop(input);

    set_phase("system-tray-stop");
    #[cfg(windows)]
    drop(tray);
    #[cfg(not(windows))]
    tray::stop();

    #[cfg(windows)]
    {
        set_phase("restore-nvprefs");
        drop(nvprefs);
        crate::desk::release_work_areas();
    }

    set_phase("session-history-shutdown");
    drop(history);

    set_phase("main-cleanup-return");
    shutdown::get_exit_code()
}
