//! Connected displays and their modes, for offering "stream at the size of
//! this screen" presets. CoreGraphics on macOS, GDI on Windows, sysfs on Linux.

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub name: String,
    pub builtin: bool,
    pub main: bool,
    /// Largest pixel mode the panel supports (its native resolution).
    pub native: (i32, i32),
    /// Backing pixel size of the mode currently in use.
    pub current: (i32, i32),
    /// Logical (point) size of the current mode: what the UI "looks like".
    pub points: (i32, i32),
    /// Refresh rate of the current mode, 0 when unknown (some panels report 0).
    pub refresh_hz: i32,
    /// Native width with the height below the camera housing, for built-in
    /// displays with a notch (macOS full-screen Spaces use this area).
    pub below_notch: Option<(i32, i32)>,
}

impl DisplayInfo {
    /// Distinct (label, size) choices for this display, native first.
    pub fn resolutions(&self) -> Vec<(String, (i32, i32))> {
        let mut out: Vec<(String, (i32, i32))> = Vec::new();
        let mut push = |label: &str, size: (i32, i32)| {
            if size.0 > 0 && size.1 > 0 && !out.iter().any(|(_, s)| *s == size) {
                out.push((format!("{} · {label}", self.name), size));
            }
        };
        push("Native", self.native);
        if let Some(b) = self.below_notch {
            push("Below notch", b);
        }
        push("Current", self.current);
        push("Points", self.points);
        out
    }
}

pub fn displays() -> Vec<DisplayInfo> {
    #[cfg(target_os = "macos")]
    {
        macos::displays()
    }
    #[cfg(windows)]
    {
        windows_displays::displays()
    }
    #[cfg(target_os = "linux")]
    {
        linux::displays()
    }
}

/// The display macOS treats as primary (menu bar).
pub fn primary_display() -> Option<DisplayInfo> {
    displays().into_iter().find(|d| d.main)
}

/// Every display-derived resolution choice, de-duplicated across displays.
pub fn display_resolutions() -> Vec<(String, (i32, i32))> {
    let mut out: Vec<(String, (i32, i32))> = Vec::new();
    for d in displays() {
        for (label, size) in d.resolutions() {
            if !out.iter().any(|(_, s)| *s == size) {
                out.push((label, size));
            }
        }
    }
    out
}

/// Refresh rates of connected displays (deduplicated, ascending).
pub fn display_refresh_rates() -> Vec<(String, i32)> {
    let mut out: Vec<(String, i32)> = Vec::new();
    for d in displays() {
        if d.refresh_hz > 0 && !out.iter().any(|(_, r)| *r == d.refresh_hz) {
            out.push((d.name.clone(), d.refresh_hz));
        }
    }
    out.sort_by_key(|(_, r)| *r);
    out
}

#[cfg(target_os = "macos")]
mod macos {
    use super::DisplayInfo;
    use std::ffi::c_void;

    type CGDirectDisplayID = u32;
    type CGDisplayModeRef = *mut c_void;
    type CFArrayRef = *const c_void;
    type CFTypeRef = *const c_void;
    type CFIndex = isize;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGGetActiveDisplayList(max: u32, displays: *mut CGDirectDisplayID, count: *mut u32) -> i32;
        fn CGMainDisplayID() -> CGDirectDisplayID;
        fn CGDisplayIsBuiltin(display: CGDirectDisplayID) -> i32;
        fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
        fn CGDisplayCopyAllDisplayModes(display: CGDirectDisplayID, options: CFTypeRef) -> CFArrayRef;
        fn CGDisplayModeGetWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetHeight(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetPixelWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetRefreshRate(mode: CGDisplayModeRef) -> f64;
        fn CGDisplayModeRelease(mode: CGDisplayModeRef);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(array: CFArrayRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: CFIndex) -> *const c_void;
        fn CFRelease(cf: CFTypeRef);
    }

    pub fn displays() -> Vec<DisplayInfo> {
        let mut ids = [0u32; 16];
        let mut count = 0u32;
        // SAFETY: plain C calls with a correctly sized output buffer; every
        // CF/CG object we copy is released before returning.
        unsafe {
            if CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) != 0 {
                return Vec::new();
            }
            let main = CGMainDisplayID();
            let mut out = Vec::new();
            let mut external = 0;
            for &id in &ids[..count as usize] {
                let mode = CGDisplayCopyDisplayMode(id);
                if mode.is_null() {
                    continue;
                }
                let points = (CGDisplayModeGetWidth(mode) as i32, CGDisplayModeGetHeight(mode) as i32);
                let current = (CGDisplayModeGetPixelWidth(mode) as i32, CGDisplayModeGetPixelHeight(mode) as i32);
                let refresh_hz = CGDisplayModeGetRefreshRate(mode).round() as i32;
                CGDisplayModeRelease(mode);

                let builtin = CGDisplayIsBuiltin(id) != 0;
                let mut native = current;
                let mut sizes: Vec<(i32, i32)> = Vec::new();
                let modes = CGDisplayCopyAllDisplayModes(id, std::ptr::null());
                if !modes.is_null() {
                    for i in 0..CFArrayGetCount(modes) {
                        let m = CFArrayGetValueAtIndex(modes, i) as CGDisplayModeRef;
                        let size = (CGDisplayModeGetPixelWidth(m) as i32, CGDisplayModeGetPixelHeight(m) as i32);
                        if (size.0 as i64 * size.1 as i64) > (native.0 as i64 * native.1 as i64) {
                            native = size;
                        }
                        sizes.push(size);
                    }
                    CFRelease(modes);
                }
                // Same heuristic as Moonlight's StreamUtils::getNativeDesktopMode: on a
                // built-in panel, a mode with the native width but a slightly smaller
                // height is the "below the camera housing" mode.
                let below_notch = if builtin {
                    sizes.iter().copied().filter(|s| s.0 == native.0 && s.1 < native.1 && s.1 + 200 >= native.1).max_by_key(|s| s.1)
                } else {
                    None
                };
                let name = if builtin {
                    "Built-in display".to_string()
                } else {
                    external += 1;
                    if id == main { format!("External display {external} (main)") } else { format!("External display {external}") }
                };
                out.push(DisplayInfo { name, builtin, main: id == main, native, current, points, refresh_hz, below_notch });
            }
            // Built-in / main first so the most likely target is on top.
            out.sort_by_key(|d| !d.builtin);
            out
        }
    }
}

#[cfg(windows)]
mod windows_displays {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::core::PCWSTR;

    use super::DisplayInfo;

    pub fn displays() -> Vec<DisplayInfo> {
        let mut out = Vec::new();
        for i in 0.. {
            let mut device = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            if !unsafe { EnumDisplayDevicesW(None, i, &mut device, 0) }.as_bool() {
                break;
            }
            let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
            if !device.StateFlags.contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)
                || !unsafe { EnumDisplaySettingsW(PCWSTR(device.DeviceName.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool()
            {
                continue;
            }
            let (mut dpi, mut dpi_y) = (96, 96);
            unsafe {
                let position = mode.Anonymous1.Anonymous2.dmPosition;
                let monitor = MonitorFromPoint(POINT { x: position.x, y: position.y }, MONITOR_DEFAULTTONEAREST);
                let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
            }
            // The largest mode may be one the driver scales down, so it doesn't tell the native resolution
            let current = (mode.dmPelsWidth as i32, mode.dmPelsHeight as i32);
            let main = device.StateFlags.contains(DISPLAY_DEVICE_PRIMARY_DEVICE);
            out.push(DisplayInfo {
                name: format!("Display {}{}", out.len() + 1, if main { " (main)" } else { "" }),
                builtin: false,
                main,
                native: current,
                current,
                points: (current.0 * 96 / dpi as i32, current.1 * 96 / dpi as i32),
                refresh_hz: mode.dmDisplayFrequency as i32,
                below_notch: None,
            });
        }
        out.sort_by_key(|d| !d.main);
        out
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::DisplayInfo;

    // ponytail: sysfs has neither the scale nor the refresh rate, ask the compositor if presets need them
    pub fn displays() -> Vec<DisplayInfo> {
        let mut out: Vec<DisplayInfo> = std::fs::read_dir("/sys/class/drm")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                // "card1-eDP-1"
                let name = entry.file_name().into_string().ok()?;
                let (_, connector) = name.split_once('-')?;
                let read = |file| std::fs::read_to_string(entry.path().join(file)).ok();
                if read("enabled")?.trim() != "enabled" {
                    return None;
                }
                // The preferred mode comes first
                let modes = read("modes")?;
                let (w, h) = modes.lines().next()?.split_once('x')?;
                let native = (w.parse().ok()?, h.parse().ok()?);
                Some(DisplayInfo {
                    builtin: ["eDP", "LVDS", "DSI"].iter().any(|kind| connector.starts_with(kind)),
                    name: connector.into(),
                    main: false,
                    native,
                    current: native,
                    points: native,
                    refresh_hz: 0,
                    below_notch: None,
                })
            })
            .collect();
        out.sort_by_key(|d| (!d.builtin, d.name.clone()));
        if let Some(first) = out.first_mut() {
            first.main = true;
        }
        out
    }
}
