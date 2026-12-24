//! Host settings that fight the streaming of windows, off while any desk is open.
//!
//! Windows' own window management fights the client's: dragging to an edge or hovering a maximize
//! button (Snap Layouts) tiles windows on the host behind the client's back. Off for the
//! logged-in user while any desk is open, as the Settings app turns it off; the user's values are
//! kept under HKCU\Software\Sloplight\DeskTweaks until restored, so a crash restores them with
//! the next desk.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use log::{info, warn};
use parking_lot::Mutex;
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, WPARAM};
use windows::Win32::System::Registry::{
    HKEY, KEY_READ, KEY_WRITE, REG_DWORD, RRF_RT_REG_DWORD, RegCloseKey, RegDeleteKeyValueW,
    RegDeleteKeyW, RegGetValueW, RegOpenCurrentUser, RegSetKeyValueW,
};
use windows::Win32::System::Threading::INFINITE;
use windows::Win32::UI::WindowsAndMessaging::{
    ANIMATIONINFO, GetCaretBlinkTime, HWND_BROADCAST, SMTO_ABORTIFHUNG, SPI_GETANIMATION,
    SPI_GETCLIENTAREAANIMATION, SPI_GETCOMBOBOXANIMATION, SPI_GETMENUANIMATION, SPI_GETMENUFADE,
    SPI_GETSELECTIONFADE, SPI_GETTOOLTIPANIMATION, SPI_GETTOOLTIPFADE, SPI_GETWINARRANGING,
    SPI_SETANIMATION, SPI_SETCLIENTAREAANIMATION, SPI_SETCOMBOBOXANIMATION, SPI_SETMENUANIMATION,
    SPI_SETMENUFADE, SPI_SETSELECTIONFADE, SPI_SETTOOLTIPANIMATION, SPI_SETTOOLTIPFADE,
    SPI_SETWINARRANGING, SPIF_SENDCHANGE, SYSTEM_PARAMETERS_INFO_ACTION,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageTimeoutW, SetCaretBlinkTime,
    SystemParametersInfoW, WM_SETTINGCHANGE,
};
use windows::core::{BOOL, PCWSTR, w};

use crate::win::{get_user_token, impersonate};

const BACKUP_KEY: PCWSTR = w!(r"Software\Sloplight\DeskTweaks");
const EXPLORER_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced");
const SNAP_VALUES: [PCWSTR; 3] = [
    w!("EnableSnapAssistFlyout"),
    w!("EnableSnapBar"),
    w!("SnapAssist"),
];
/// A value the user doesn't have, deleted again on restore
const ABSENT: u32 = u32::MAX;

/// UI animations, off while windows are streamed: a menu that slides or fades in is half drawn
/// for a while, and a stream shows every one of those frames. Live settings only (not saved to
/// the profile): a crash leaves them off until the next sign-in at worst.
const ANIMATIONS: [(SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_ACTION); 7] = [
    (SPI_GETCLIENTAREAANIMATION, SPI_SETCLIENTAREAANIMATION),
    (SPI_GETMENUANIMATION, SPI_SETMENUANIMATION),
    (SPI_GETMENUFADE, SPI_SETMENUFADE),
    (SPI_GETCOMBOBOXANIMATION, SPI_SETCOMBOBOXANIMATION),
    (SPI_GETTOOLTIPANIMATION, SPI_SETTOOLTIPANIMATION),
    (SPI_GETTOOLTIPFADE, SPI_SETTOOLTIPFADE),
    (SPI_GETSELECTIONFADE, SPI_SETSELECTIONFADE),
];

static WANTED: AtomicBool = AtomicBool::new(false);
static QUIET_WANTED: AtomicBool = AtomicBool::new(false);
static HELD: Mutex<Held> = Mutex::new(Held {
    animations: None,
    min_animate: None,
    caret_blink: None,
});

/// The user's values of what is off now
struct Held {
    /// None while nothing is off
    animations: Option<[BOOL; ANIMATIONS.len()]>,
    /// Windows' minimize / maximize / restore animation ("animate windows when minimizing and
    /// maximizing"): a phone switching workspaces does both
    min_animate: Option<i32>,
    caret_blink: Option<u32>,
}

/// Wants the tweaks applied, `quiet` for a desk that is quiet when idle, or restored.
///
/// The settings broadcast takes seconds when some window is slow to answer: never on the request
/// that opens or closes a desk. Each worker brings the host to the state wanted when it runs, so
/// the order the workers run in does not matter (an open and a quick close end restored).
pub fn set_wanted(wanted: Option<bool>) {
    if let Some(quiet) = wanted {
        QUIET_WANTED.store(quiet, Ordering::SeqCst);
    }
    WANTED.store(wanted.is_some(), Ordering::SeqCst);
    thread::spawn(|| {
        let mut held = HELD.lock();
        let wanted = WANTED.load(Ordering::SeqCst);
        if wanted {
            held.apply();
        } else {
            held.restore();
        }
        held.hold_caret(wanted && QUIET_WANTED.load(Ordering::SeqCst));
    });
}

/// Runs with the logged-in user's HKCU open (we run as SYSTEM)
fn with_user_hive(run: impl FnOnce(HKEY)) {
    let Some(token) = get_user_token(true) else {
        warn!("Desk: no logged-in user for host tweaks");
        return;
    };
    impersonate(&token, || {
        let mut user = HKEY::default();
        if unsafe { RegOpenCurrentUser((KEY_READ | KEY_WRITE).0, &mut user) } == ERROR_SUCCESS {
            run(user);
            let _ = unsafe { RegCloseKey(user) };
        }
    });
}

fn read_value(user: HKEY, key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4;
    let data = Some((&raw mut value).cast());
    let read = unsafe {
        RegGetValueW(
            user,
            key,
            name,
            RRF_RT_REG_DWORD,
            None,
            data,
            Some(&mut size),
        )
    };
    (read == ERROR_SUCCESS).then_some(value)
}

fn write_value(user: HKEY, key: PCWSTR, name: PCWSTR, value: u32) {
    let data = Some((&raw const value).cast());
    let _ = unsafe { RegSetKeyValueW(user, key, name, REG_DWORD.0, data, 4) };
}

fn announce_settings() {
    for (action, name) in [
        (SPI_SETWINARRANGING.0 as usize, w!("WindowMetrics")),
        (0, w!("TraySettings")),
    ] {
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                WPARAM(action),
                LPARAM(name.0 as isize),
                SMTO_ABORTIFHUNG,
                500,
                None,
            )
        };
    }
}

fn set_parameter(action: SYSTEM_PARAMETERS_INFO_ACTION, number: u32, value: *mut c_void) -> bool {
    unsafe { SystemParametersInfoW(action, number, Some(value), SPIF_SENDCHANGE) }.is_ok()
}

fn get_parameter<T>(action: SYSTEM_PARAMETERS_INFO_ACTION, size: u32, mut value: T) -> Option<T> {
    let flags = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    unsafe { SystemParametersInfoW(action, size, Some((&raw mut value).cast()), flags) }
        .ok()
        .map(|()| value)
}

fn set_min_animate(value: i32) {
    let mut info = ANIMATIONINFO {
        cbSize: size_of::<ANIMATIONINFO>() as u32,
        iMinAnimate: value,
    };
    set_parameter(SPI_SETANIMATION, info.cbSize, (&raw mut info).cast());
}

impl Held {
    fn apply(&mut self) {
        if self.animations.is_some() {
            return;
        }
        let arranging = get_parameter(SPI_GETWINARRANGING, 0, BOOL(1)).unwrap_or(BOOL(1));
        with_user_hive(|user| {
            if read_value(user, BACKUP_KEY, w!("Saved")).is_none() {
                for name in SNAP_VALUES {
                    let value = read_value(user, EXPLORER_KEY, name).unwrap_or(ABSENT);
                    write_value(user, BACKUP_KEY, name, value);
                }
                let arranging = arranging.as_bool().into();
                write_value(user, BACKUP_KEY, w!("WinArranging"), arranging);
                write_value(user, BACKUP_KEY, w!("Saved"), 1);
            }
            for name in SNAP_VALUES {
                write_value(user, EXPLORER_KEY, name, 0);
            }
        });
        let set = set_parameter(SPI_SETWINARRANGING, 0, std::ptr::null_mut());
        self.animations = Some(ANIMATIONS.map(|(get, set)| {
            let was = get_parameter(get, 0, BOOL(0)).unwrap_or_default();
            // These take the value as the pointer argument
            set_parameter(set, 0, std::ptr::null_mut());
            was
        }));
        let size = size_of::<ANIMATIONINFO>() as u32;
        let info = ANIMATIONINFO {
            cbSize: size,
            iMinAnimate: 0,
        };
        if let Some(info) = get_parameter(SPI_GETANIMATION, size, info) {
            self.min_animate = Some(info.iMinAnimate);
            set_min_animate(0);
        }
        announce_settings();
        info!(
            "Desk: window snapping off on the host while streaming windows (spi {}, was {})",
            if set { "ok" } else { "failed" },
            arranging.0
        );
    }

    fn restore(&mut self) {
        let Some(animations) = self.animations.take() else {
            return;
        };
        let mut arranging = 1;
        with_user_hive(|user| {
            if read_value(user, BACKUP_KEY, w!("Saved")).is_none() {
                return;
            }
            for name in SNAP_VALUES {
                match read_value(user, BACKUP_KEY, name).unwrap_or(ABSENT) {
                    ABSENT => {
                        let _ = unsafe { RegDeleteKeyValueW(user, EXPLORER_KEY, name) };
                    }
                    value => write_value(user, EXPLORER_KEY, name, value),
                }
            }
            arranging = read_value(user, BACKUP_KEY, w!("WinArranging")).unwrap_or(1);
            let _ = unsafe { RegDeleteKeyW(user, BACKUP_KEY) };
        });
        let null = std::ptr::null_mut();
        set_parameter(SPI_SETWINARRANGING, u32::from(arranging != 0), null);
        for ((_, set), was) in ANIMATIONS.into_iter().zip(animations) {
            set_parameter(set, 0, was.0 as usize as *mut c_void);
        }
        if let Some(value) = self.min_animate.take() {
            set_min_animate(value);
        }
        announce_settings();
        info!("Desk: window snapping restored on the host");
    }

    /// The host's text cursor, still while a quiet desk is open: a blinking one is a change on
    /// the screen twice a second, a frame each to send
    fn hold_caret(&mut self, quiet: bool) {
        if quiet && self.caret_blink.is_none() {
            let blink = match unsafe { GetCaretBlinkTime() } {
                0 => 530,
                blink => blink,
            };
            self.caret_blink = Some(blink);
            let _ = unsafe { SetCaretBlinkTime(INFINITE) };
            info!(
                "Desk: the host's text cursor stops blinking while windows are streamed (was {blink} ms)"
            );
        } else if !quiet && let Some(blink) = self.caret_blink.take() {
            let _ = unsafe { SetCaretBlinkTime(blink) };
            info!("Desk: the host's text cursor blinks again");
        }
    }
}
