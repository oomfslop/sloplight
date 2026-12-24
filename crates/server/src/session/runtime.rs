//! What all the sessions share: the platform's streaming state, the displays and the settings,
//! restored once nothing streams. Unless noted, the caller holds the lifecycle gate.

use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(any(windows, target_os = "linux"))]
use std::time::Duration;

#[cfg(any(windows, target_os = "linux"))]
use log::{debug, info};
#[cfg(windows)]
use log::warn;
use parking_lot::Mutex;

use crate::rtsp::launches;
use crate::{admission, monitor, process, settings, streams, topology};
#[cfg(windows)]
use crate::{dhhost, launch, sudovda};
#[cfg(target_os = "linux")]
use crate::linux_display;

/// The started sessions that weren't joined yet
pub static RUNNING: AtomicU32 = AtomicU32::new(0);
pub static TEARDOWNS: AtomicU32 = AtomicU32::new(0);
static CLEANUPS: AtomicU32 = AtomicU32::new(0);

struct Shared {
    platform_started: bool,
    cleanup_armed: bool,
    restores_displays: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    paused_restore_dispatched: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    virtual_display: Option<[u8; 16]>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    platform_started: false,
    cleanup_armed: false,
    restores_displays: false,
    paused_restore_dispatched: false,
    virtual_display: None,
});

/// Counts one more until dropped
pub struct Reservation(&'static AtomicU32);

impl Reservation {
    pub fn new(counter: &'static AtomicU32) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Reservation(counter)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Keeps a display cleanup visible while no session or launch stands for it
pub fn reserve_cleanup() -> Reservation {
    Reservation::new(&CLEANUPS)
}

/// Doesn't need the lifecycle gate
#[cfg(windows)]
pub fn is_cleaning_up() -> bool {
    CLEANUPS.load(Ordering::Acquire) != 0
}

/// Whether something streams or will, or displays are being restored after it
#[cfg(windows)]
pub fn is_busy() -> bool {
    // Each writer publishes its successor before it ends, so sampling the cleanups on both sides
    // misses neither handoff: a launch's cleanup reservation to its pending launch, and a teardown
    // to its cleanup reservation
    let is_restoring = || dhhost::is_cleanup_in_progress() || is_cleaning_up();
    is_restoring() || launches::has_activity(true) || is_restoring()
}

/// Doesn't need the lifecycle gate
pub fn is_tearing_down() -> bool {
    TEARDOWNS.load(Ordering::Acquire) != 0
}

#[derive(Default)]
pub struct Finalize {
    /// The caller is a session that is being joined
    pub ignores_current_teardown: bool,
    /// The caller applies the deferred settings itself
    pub keeps_deferred_settings: bool,
    pub restores_displays: bool,
    /// All zero without one
    pub virtual_display: [u8; 16],
}

/// Whether a launch, a session or a teardown other than the ignored one may still capture.
/// Doesn't need the lifecycle gate.
pub fn has_capture_owner(ignores_current_teardown: bool) -> bool {
    launches::has_pending_or_starting(true)
        || launches::count_sessions() > 0
        || RUNNING.load(Ordering::Acquire) != 0
        || TEARDOWNS.load(Ordering::Acquire) > u32::from(ignores_current_teardown)
}

pub fn has_shared_owner(ignores_current_teardown: bool) -> bool {
    topology::are_mutations_fenced()
        || has_capture_owner(ignores_current_teardown)
        || if cfg!(target_os = "linux") {
            topology::has_live_managed_client()
        } else {
            !topology::get_managed_client_ids().is_empty()
        }
}

pub fn arm_cleanup(virtual_display: [u8; 16]) {
    let mut shared = SHARED.lock();
    shared.cleanup_armed = true;
    if virtual_display != [0; 16] {
        shared.virtual_display = Some(virtual_display);
    }
}

/// Called after the game's transports stopped. Other capture owners defer the display removal
/// until the final idle cleanup, and Remote Monitor and Remote Input owners survive it.
pub fn release_terminated_game_displays() {
    let _cleanup = reserve_cleanup();
    // Resume may reserve a normal identity the app never received. End every game role, including
    // paused owners, while retaining monitor roles.
    topology::release_all_normal_game_identities();
    #[cfg(windows)]
    {
        if has_capture_owner(false) {
            return;
        }
        // Shared-mode displays have no normal identity token: remove only this exact target, as
        // the generic cleanup would also remove peers
        let Some(display) = SHARED.lock().virtual_display else {
            return;
        };
        if topology::get_protected_monitor_ids()
            .iter()
            .any(|client| launch::win::get_stable_guid(client) == display)
        {
            return;
        }
        if launch::win::remove_display(display) {
            SHARED.lock().virtual_display = None;
        } else {
            warn!("Failed to remove the terminated game's virtual display.");
        }
    }
}

pub fn start_platform() {
    #[cfg(windows)]
    dhhost::cancel_final_restore_removal();
    let mut shared = SHARED.lock();
    shared.cleanup_armed = true;
    shared.paused_restore_dispatched = false;
    if shared.platform_started {
        return;
    }
    shared.platform_started = true;
    drop(shared);
    #[cfg(windows)]
    crate::host_tuning::start();
}

/// Restores the shared state once nothing owns it, false when something still does
pub fn finalize(reason: &str, options: Finalize) -> bool {
    let ignores_teardown = options.ignores_current_teardown;
    #[cfg(target_os = "linux")]
    topology::release_idle_normal_game_identities(
        process::get_app_id() > 0,
        has_capture_owner(ignores_teardown),
    );
    #[cfg(not(target_os = "linux"))]
    topology::release_drained_normal_game_identities();
    monitor::reconcile_owners();
    if !SHARED.lock().cleanup_armed {
        return false;
    }
    arm_cleanup(options.virtual_display);
    SHARED.lock().restores_displays |= options.restores_displays;

    let has_capture = has_capture_owner(ignores_teardown);
    // A paused app intentionally keeps its normal identity for Resume, but crash recovery has
    // authority only while capture is live. Retire each drained normal-only worker at the final
    // capture boundary. A Remote Monitor sharing that stable identity retains its worker, and any
    // live or starting peer defers this boundary for every display.
    #[cfg(windows)]
    {
        let retiring = topology::get_idle_recovery_client_ids(has_capture);
        for client in &retiring {
            let guid = launch::win::to_guid(launch::win::get_stable_guid(client));
            dhhost::cancel_recovery_monitors(Some(guid));
        }
        if !retiring.is_empty() {
            info!(
                "Virtual display recovery: disengaged {} paused normal-game monitor(s) at the final capture boundary.",
                retiring.len()
            );
        }
    }

    if topology::are_mutations_fenced()
        || has_capture
        || !topology::get_managed_client_ids().is_empty()
    {
        // A normal game's reservation survives pause for Resume. Restoring the physical desktop
        // must not release that reservation or finalize its platform lifetime. Remote Monitors
        // (even on the same identity) and every live, starting or ending capture owner remain
        // protected.
        #[cfg(windows)]
        if !has_capture
            && !SHARED.lock().paused_restore_dispatched
            && process::get_app_id() > 0
            && settings::get().video.dd.config_revert_on_disconnect
            && topology::is_physical_restore_allowed()
        {
            let dispatched = dhhost::revert(true, false, false, true, false);
            SHARED.lock().paused_restore_dispatched = dispatched;
        }
        return false;
    }

    settings::set_output_override(None);
    #[cfg(windows)]
    {
        dhhost::clear_pending_apply();
        super::cancel_deferred_start();
    }
    #[cfg(any(windows, target_os = "linux"))]
    release_displays(reason);
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = reason;

    let was_started = std::mem::take(&mut SHARED.lock().platform_started);
    if was_started {
        #[cfg(windows)]
        crate::host_tuning::stop();
    }
    // A Remote Input or Monitor record can own the runtime settings without ever launching a
    // process. Restore them once the last shared owner is gone, but keep a paused app's.
    if process::get_app_id() <= 0 {
        settings::set_overrides(&Default::default());
        settings::apply_now(None);
    }
    if !options.keeps_deferred_settings {
        settings::apply_deferred();
    }
    let mut shared = SHARED.lock();
    shared.cleanup_armed = false;
    shared.paused_restore_dispatched = false;
    shared.restores_displays = false;
    shared.virtual_display = None;
    true
}

/// Removes or restores the displays after the last stream, or keeps them for a paused app
#[cfg(any(windows, target_os = "linux"))]
fn release_displays(reason: &str) {
    let dd = settings::get().video.dd;
    let paused = process::get_app_id() > 0;
    #[cfg(windows)]
    let reverts_app = !paused && process::consume_deferred_display_revert();
    #[cfg(not(windows))]
    let reverts_app = false;
    // A restore is asynchronous: the virtual display stays until the helper restored the physical
    // topology
    let restores = dd.config_revert_on_disconnect
        || reverts_app
        || (!paused && SHARED.lock().restores_displays);
    let timeout = dd.paused_virtual_display_timeout_secs.max(0) as u64;
    let delays_cleanup = paused && !restores && timeout > 0;
    let keeps_display = paused && !restores && timeout == 0;

    #[cfg(windows)]
    {
        let virtual_display = SHARED.lock().virtual_display;
        // Crash recovery must not recreate a virtual display for an idle session, even when the
        // display is kept for a restore or a later resume. A later launch or resume arms a fresh
        // worker.
        dhhost::cancel_recovery_monitors(None);
        info!(
            "Virtual display recovery: disengaged after final {} stream (reason={reason}).",
            if paused { "paused" } else { "ended" }
        );
        if delays_cleanup {
            info!(
                "Display cleanup: shared stream runtime paused with revert-on-disconnect disabled; scheduling virtual display removal without display restore in {timeout}s."
            );
            schedule_paused_cleanup(Duration::from_secs(timeout), virtual_display);
        } else if keeps_display {
            debug!(
                "Display cleanup: shared stream runtime is paused; keeping virtual display alive (config_revert_on_disconnect=false, paused timeout disabled)."
            );
        } else if restores {
            info!(
                "Display restore: final stream ended; dispatching restore while keeping virtual display alive."
            );
            let removes_display = !paused && dd.remove_virtual_display_after_restore;
            if !dhhost::revert(true, false, false, false, removes_display) {
                debug!(
                    "Display helper: restore dispatch failed after final stream; virtual display remains active."
                );
            }
        } else {
            PAUSED_CLEANUPS.fetch_add(1, Ordering::AcqRel);
            dhhost::run_cleanup(
                if paused { "shared_runtime_paused" } else { reason },
                false,
                virtual_display.map(launch::win::to_guid),
                true,
                false,
            );
            if paused {
                info!(
                    "Display cleanup: shared stream runtime paused with revert-on-disconnect disabled; removed virtual display(s) without restoring physical display configuration."
                );
            }
        }
        sudovda::restore_physical_hdr_profiles();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = reason;
        if delays_cleanup {
            info!("Linux private display: stream paused; scheduling output restore in {timeout}s.");
            linux_display::schedule_revert(
                Duration::from_secs(timeout),
                "paused-session timeout".into(),
            );
        } else if keeps_display {
            debug!("Linux private display: keeping the private output active for resume.");
        } else if dd.config_revert_delay > 0 {
            linux_display::schedule_revert(
                Duration::from_millis(dd.config_revert_delay as u64),
                "stream-end delay".into(),
            );
        } else {
            linux_display::revert();
        }
    }
}

/// The generation of the last scheduled cleanup
#[cfg(windows)]
static PAUSED_CLEANUPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
fn schedule_paused_cleanup(timeout: Duration, virtual_display: Option<[u8; 16]>) {
    let generation = PAUSED_CLEANUPS.fetch_add(1, Ordering::AcqRel) + 1;
    let ticket = admission::get_ticket();
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        let Some(_activity) = admission::enter_start(ticket) else {
            return;
        };
        let _cleanup = reserve_cleanup();
        let _lifecycle = admission::Lifecycle::lock();
        if PAUSED_CLEANUPS.load(Ordering::Acquire) != generation
            || has_shared_owner(false)
            || process::get_app_id() <= 0
        {
            return;
        }
        info!(
            "Display cleanup: paused stream timeout reached; removing virtual display(s) (reason=shared_runtime_paused)."
        );
        let result = dhhost::run_cleanup(
            "paused_session_timeout",
            false,
            virtual_display.map(launch::win::to_guid),
            true,
            false,
        );
        if result.helper_revert_dispatched {
            dhhost::stop_watchdog(false);
        }
    });
}

/// Doesn't need the lifecycle gate
#[cfg(windows)]
pub fn cancel_paused_cleanup() {
    PAUSED_CLEANUPS.fetch_add(1, Ordering::AcqRel);
    dhhost::cancel_final_restore_removal();
}

/// The host's shortcut: ends all the streams and the app, and restores the desktop.
/// `is_authorized` is checked again after every wait.
#[cfg(windows)]
pub fn terminate_from_host(is_authorized: &dyn Fn() -> bool) {
    let drained = admission::terminate(is_authorized, || {
        crate::streams::run_exclusive(|| {
            if is_authorized() {
                end_everything();
            }
        });
    });
    if !drained {
        warn!(
            "Host end-stream shortcut: authorization changed or in-process activity did not drain within 30 seconds; physical recovery was not attempted."
        );
    }
}

#[cfg(windows)]
fn end_everything() {
    let _cleanup = reserve_cleanup();
    info!(
        "Host end-stream shortcut: ending all streams and restoring the physical desktop."
    );
    // The running teardowns and expirations have drained. The joins take the lifecycle gate
    // themselves: admission was closed without it, so a nested cleanup can't deadlock on it.
    launches::terminate_all(false);
    process::terminate(false, false, false, false);
    monitor::shutdown();
    {
        // Finish the ordinary cleanup and settings before the final physical restore
        let _lifecycle = admission::Lifecycle::lock();
        finalize(
            "host_end_stream",
            Finalize {
                restores_displays: true,
                ..Default::default()
            },
        );
        // It may have refused because nothing was armed or because ownership remained after a
        // topology failure. Only the former is safe to finish.
        if has_shared_owner(false) || !topology::is_shutdown_complete() {
            log::error!(
                "Host end-stream shortcut: runtime/display ownership remains; physical recovery deferred. Retry after the teardown or topology failure is resolved."
            );
            return;
        }
    }
    let cleanup = dhhost::terminate_all("end_stream_hotkey");
    if !cleanup.virtual_displays_removed || !cleanup.physical_display_recovered {
        warn!(
            "Host end-stream shortcut: display recovery did not confirm an active physical monitor."
        );
    }
}

/// After the GameStream and web servers stopped
pub fn shut_down() {
    {
        let _lifecycle = admission::Lifecycle::lock();
        finalize(
            "shutdown",
            Finalize {
                restores_displays: true,
                ..Default::default()
            },
        );
    }
    launches::terminate_all(false);
    monitor::shutdown();
    streams::cleanup_idle_display();
}
