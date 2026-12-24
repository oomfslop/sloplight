//! The virtual display driver streams use, and SudoVDA next to it for app-window desks

use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use log::{debug, error, warn};
use windows::core::GUID;

use crate::vdbackend::{self, Driver};
use crate::win_capture::adapter;
use crate::{
    dhclient, dhhost, displays, settings, sudovda, sunshine_vd, vdisplay, vdriver,
};

/// Values are in the web UI's metadata
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum DriverStatus {
    Ok = 0,
    Unknown = 1,
    Failed = -1,
    VersionIncompatible = -2,
    WatchdogFailed = -3,
}

impl DriverStatus {
    pub fn get_name(self) -> &'static str {
        match self {
            Self::Ok => "ready",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
            Self::VersionIncompatible => "version_incompatible",
            Self::WatchdogFailed => "watchdog_failed",
        }
    }
}

/// With the driver it was observed of, which a changed setting doesn't change
static STATUS: Mutex<(DriverStatus, Option<Driver>)> = Mutex::new((DriverStatus::Unknown, None));
/// 0 for the configured one
static CLIENT_SCALE_PERCENT: AtomicI32 = AtomicI32::new(0);

pub fn get_status() -> (DriverStatus, Option<Driver>) {
    *STATUS.lock().unwrap()
}

pub fn set_status(status: DriverStatus, driver: Option<Driver>) {
    *STATUS.lock().unwrap() = (status, driver);
}

pub fn is_ready() -> bool {
    get_status().0 == DriverStatus::Ok
}

pub fn get_driver() -> Driver {
    Driver::of(dhhost::uses_sunshine_driver())
}

/// Opens the driver unless it's ready
pub fn ensure_open() -> DriverStatus {
    if is_ready() {
        return DriverStatus::Ok;
    }
    let driver = get_driver();
    if driver == Driver::Sudovda
        && let Some(_scope) = vdisplay::enter_mutation()
    {
        vdriver::set_sudovda_registry_defaults();
    }
    set_status(DriverStatus::Unknown, None);
    if !ensure_ready() {
        warn!(
            "Sunshine virtual display driver reported unavailable during initialization; attempting to continue."
        );
    }
    let (status, start_watchdog): (_, fn(fn()) -> bool) = match driver {
        Driver::Sunshine => (sunshine_vd::open(), sunshine_vd::start_watchdog),
        Driver::Sudovda => (sudovda::open(), sudovda::start_watchdog),
    };
    if status == DriverStatus::Ok && !start_watchdog(handle_watchdog_failure) {
        handle_watchdog_failure();
    }
    get_status().0
}

fn handle_watchdog_failure() {
    STATUS.lock().unwrap().0 = DriverStatus::WatchdogFailed;
    close();
}

pub fn close() {
    if let Some(_scope) = vdisplay::enter_mutation() {
        sunshine_vd::close();
        sudovda::close();
    }
}

pub fn ensure_ready() -> bool {
    match get_driver() {
        Driver::Sunshine => sunshine_vd::ensure_ready(),
        Driver::Sudovda => sudovda::ensure_ready(),
    }
}

pub fn remove(guid: GUID) -> bool {
    match get_driver() {
        Driver::Sunshine => sunshine_vd::remove(guid),
        Driver::Sudovda => sudovda::remove(guid),
    }
}

/// Asks the driver to render its next displays with the configured GPU
pub fn apply_render_adapter(driver: Driver, context: &str) -> bool {
    let adapter = match adapter::resolve_preferred() {
        Ok(adapter) => adapter,
        Err(reason) => {
            let video = settings::get().video;
            error!(
                "Virtual-display render-adapter preference could not be resolved for {context} (configured_name='{}', configured_pnp_id='{}', status={}). No fallback adapter will be used.",
                video.adapter_name.to_str(),
                video.adapter_pnp_id.to_str(),
                reason.get_name()
            );
            return false;
        }
    };
    let set_render_adapter = match driver {
        Driver::Sunshine => sunshine_vd::set_render_adapter,
        Driver::Sudovda => sudovda::set_render_adapter,
    };
    let details = &adapter.details;
    let is_accepted = set_render_adapter(
        details.AdapterLuid,
        &adapter.description,
        details.DedicatedVideoMemory as u64,
        details.SharedSystemMemory as u64,
    );
    if !is_accepted {
        let identity = if adapter.pnp_id.is_empty() {
            String::new()
        } else {
            format!(" ({})", adapter.pnp_id)
        };
        error!(
            "Virtual display rejected render-adapter request for '{}'{identity} during {context}. No fallback adapter will be used.",
            adapter.description
        );
    }
    is_accepted
}

/// Whether the display was created with the GPU that is configured now. This doesn't tell which
/// one the driver renders with.
pub fn does_render_adapter_match(guid: GUID, context: &str) -> bool {
    let adapter = match adapter::resolve_preferred() {
        Ok(adapter) => adapter,
        Err(reason) => {
            error!(
                "Cannot validate virtual-display render-adapter request provenance for {context} because the configured preference is unresolved (status={}).",
                reason.get_name()
            );
            return false;
        }
    };
    let does_match = match get_driver() {
        Driver::Sunshine => sunshine_vd::does_render_adapter_match,
        Driver::Sudovda => sudovda::does_render_adapter_match,
    };
    does_match(guid, adapter.details.AdapterLuid, context)
}

/// The scale the launching client asked for, used by the displays created after it; 0 for the
/// configured one
pub fn set_client_scale_percent(percent: i32) {
    CLIENT_SCALE_PERCENT.store(percent, Ordering::Relaxed);
}

/// 0 to keep Windows' choice
pub fn get_scale_percent(width: u32, height: u32) -> u32 {
    let client = CLIENT_SCALE_PERCENT.load(Ordering::Relaxed);
    if client > 0 {
        return client as u32;
    }
    match settings::get().video.dd.virtual_display_scale_percent {
        -2 => 0,
        percent @ 0.. => percent as u32,
        // Roughly 864 logical pixels on the short edge
        _ => {
            let ideal = f64::from(width.min(height)) * 100.0 / 864.0;
            let get_distance = |percent: u32| (f64::from(percent) - ideal).abs();
            vdisplay::SCALE_PERCENTAGES
                .into_iter()
                .min_by(|a, b| get_distance(*a).total_cmp(&get_distance(*b)))
                .unwrap_or(100)
        }
    }
}

/// Whether a display that isn't the driver's is active on the configured GPU
pub fn has_active_physical_display() -> bool {
    let names = vdbackend::get_physical_display_names(get_driver());
    if names.is_empty() {
        debug!("No active physical display found, returning false");
        return false;
    }
    displays::is_on_configured_adapter(&names)
}

/// Whether nothing but a virtual display could be captured
pub fn should_auto_enable() -> bool {
    if !dhhost::is_driver_installed() {
        warn!(
            "{}",
            match get_driver() {
                Driver::Sunshine =>
                    "Virtual display driver not available, not enabling virtual display.",
                Driver::Sudovda => "Suda VDA driver not installed, not enabling virtual display.",
            }
        );
        return false;
    }
    if has_active_physical_display() {
        debug!("Active physical display detected, not enabling virtual display.");
        return false;
    }
    true
}

/// Opens SudoVDA next to whichever driver streams use and feeds its watchdog; false when it isn't
/// installed or doesn't answer. It makes displays of any size, which our driver only does since
/// control protocol 3.8.
pub fn open_sudovda_for_desks() -> bool {
    static IS_FED: Mutex<bool> = Mutex::new(false);
    let mut is_fed = IS_FED.lock().unwrap();
    keep_status(|| {
        let is_open = sudovda::open() == DriverStatus::Ok
            || sudovda::ensure_ready() && sudovda::open() == DriverStatus::Ok;
        if !is_open {
            return false;
        }
        if !*is_fed {
            *is_fed =
                sudovda::start_watchdog(|| warn!("SudoVDA watchdog failed (app-window desks)"));
        }
        vdriver::set_sudovda_feeding(true);
        *is_fed
    })
}

/// The status is the streams' driver's, not that of the one a desk uses next to it
pub fn keep_status<R>(function: impl FnOnce() -> R) -> R {
    let (status, driver) = get_status();
    let result = function();
    set_status(status, driver);
    result
}

/// Removes the displays a previous run left behind while nothing streams
#[unsafe(no_mangle)]
extern "C" fn rust_virtual_display_clean_up_at_startup(is_streaming: extern "C" fn() -> bool) {
    let is_busy = || dhclient::is_shutdown_requested() || is_streaming();
    let has_leftover = || {
        dhhost::enumerate_virtual_displays()
            .iter()
            .any(|display| display.is_active)
    };
    if is_busy() || !has_leftover() || is_busy() {
        return;
    }
    warn!(
        "Startup detected active virtual display(s) with no active stream session; running cleanup."
    );
    let restores = settings::get().video.dd.config_revert_on_disconnect;
    dhhost::run_cleanup("startup_recovery", restores, None, false, false);
}

/// Before the workers that could publish output overrides are joined
#[unsafe(no_mangle)]
extern "C" fn rust_virtual_display_stop_recovery() {
    sunshine_vd::request_recovery_shutdown();
    sudovda::request_recovery_shutdown();
}

#[unsafe(no_mangle)]
extern "C" fn rust_virtual_display_join_recovery() {
    sunshine_vd::join_recovery_monitors();
    sudovda::join_recovery_monitors();
}

#[unsafe(no_mangle)]
extern "C" fn rust_virtual_display_close() {
    close();
}
