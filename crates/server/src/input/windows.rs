//! Injects input into Windows

use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use log::{debug, error, info, warn};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MAPVK_VK_TO_VSC_EX, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY, VK_APPS, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_HOME, VK_INSERT, VK_LEFT,
    VK_LWIN, VK_NEXT, VK_PAUSE, VK_PRIOR, VK_RCONTROL, VK_RIGHT, VK_RMENU, VK_RWIN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, WindowFromPoint,
    XBUTTON1, XBUTTON2,
};

use super::feedback::{self, Queue};
use super::gamepad::{self, Arrival, MotionKind, buttons, capabilities};
use super::keys::{SCAN_CODES, get_consumer_usage, get_key_usage, get_scan_usage};
use super::pointer::{self, PointerDevices};
use super::vhf::Vhf;
use super::vhf_client::Client;
use super::vhf_protocol::{Profile, is_steam_controller, select_profile};
use super::vigem::Vigem;
use super::{
    Contact, GAMEPADS, GamepadState, Geometry, Platform, SteamAttributes, Trackpad, Viewport,
    usbip, usbip_transport,
};
use crate::desk::POINTER_SHIFT;
use crate::settings;

/// The client's key could not be normalized to the US English layout
const KEY_FLAG_NON_NORMALIZED: u8 = 0x01;

#[repr(C)]
pub struct Host {
    run: unsafe extern "C" fn(
        task: unsafe extern "C" fn(*mut c_void),
        context: *mut c_void,
        delay_us: i64,
    ),
    switch_display: unsafe extern "C" fn(index: c_int),
    toggle_cursor: unsafe extern "C" fn(),
    view_geometry:
        unsafe extern "C" fn(context: *mut c_void, generation: *mut u64) -> *const Geometry,
    free_context: unsafe extern "C" fn(context: *mut c_void),
    pub sync_thread_desktop: unsafe extern "C" fn() -> bool,
    pub feedback: feedback::Host,
}

static HOST: OnceLock<Host> = OnceLock::new();

pub fn host() -> &'static Host {
    HOST.get().expect("rust_input_init was not called")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backend {
    Vigem,
    Vhf,
    Usbip,
}

/// What a held key was pressed as. It stays that until its release, whatever happens to the
/// layout or the devices meanwhile.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyRoute {
    /// Usages of the virtual keyboard
    Key(u16),
    Consumer(u16),
    SendInput,
    /// Sent nowhere
    Suppressed,
}

pub struct Injector {
    vhf: Vhf,
    pub vigem: Vigem,
    has_usbip: bool,
    gamepads: [Option<Backend>; GAMEPADS],
    /// Of clients, by their context
    pub pointers: HashMap<usize, PointerDevices>,
    has_virtual_keyboard_mouse: bool,
    key_routes: HashMap<u16, KeyRoute>,
    /// Buttons that the virtual mouse holds
    held_buttons: u8,
}

/// Used on the task pool thread, which `deinit` comes after
static INJECTOR: Mutex<Option<Injector>> = Mutex::new(None);

pub fn with_injector(run: impl FnOnce(&mut Injector)) {
    if let Some(injector) = INJECTOR.lock().unwrap().as_mut() {
        run(injector);
    }
}

fn send_input(input: INPUT) {
    let send = || unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1;
    // Injection fails for more reasons than a new desktop, UIPI for one
    if !send() && !(unsafe { (host().sync_thread_desktop)() } && send()) {
        error!("Couldn't send input");
    }
}

fn make_mouse_input(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn make_key_input(key: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(key),
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// Says where a press lands: a click that never reached its target, a menu item that did nothing
fn log_press(button: c_int) {
    let mut at = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut at);
        let window = WindowFromPoint(at);
        let root = GetAncestor(window, GA_ROOT);
        let get_class = |window| {
            let mut name = [0; 64];
            let length = GetClassNameW(window, &mut name);
            String::from_utf16_lossy(&name[..length.max(0) as usize])
        };
        info!(
            "Input trace: button {button} down at {},{} on {:#x} <{}> in {:#x} <{}>, foreground {:#x}",
            at.x,
            at.y,
            window.0 as usize,
            get_class(window),
            root.0 as usize,
            get_class(root),
            GetForegroundWindow().0 as usize
        );
    }
}

impl Injector {
    fn new() -> Injector {
        let vhf = Vhf::new();
        let backend = settings::get().input.keyboard_mouse_backend.to_str();
        let has_virtual_keyboard_mouse =
            backend != "sendinput" && vhf.open_keyboard_mouse(backend == "auto");
        let has_usbip = usbip_transport::is_available();
        info!(
            "DualSense USB/audio transport is {}",
            if has_usbip {
                "available"
            } else {
                "not installed"
            }
        );
        Injector {
            vigem: Vigem::new(vhf.available || has_usbip),
            vhf,
            has_usbip,
            gamepads: [None; GAMEPADS],
            pointers: HashMap::new(),
            has_virtual_keyboard_mouse,
            key_routes: HashMap::new(),
            held_buttons: 0,
        }
    }

    /// Once the virtual devices failed and are gone, events go through SendInput. The one that
    /// failed is not sent again.
    fn uses_virtual_keyboard_mouse(&mut self) -> bool {
        if self.has_virtual_keyboard_mouse && self.vhf.confirm_keyboard_mouse_removal() {
            self.has_virtual_keyboard_mouse = false;
        }
        self.has_virtual_keyboard_mouse
    }

    fn move_mouse(&mut self, dx: c_int, dy: c_int) {
        if self.uses_virtual_keyboard_mouse() {
            self.vhf.move_mouse(dx, dy, 0, 0);
        } else {
            send_input(make_mouse_input(MOUSEEVENTF_MOVE, dx, dy, 0));
        }
    }

    fn move_mouse_to(&mut self, viewport: &Viewport, x: f32, y: f32) {
        // A desk's secure-desktop prompt is drawn elsewhere than it is
        let [shift_x, shift_y] = POINTER_SHIFT
            .each_ref()
            .map(|shift| shift.load(Ordering::Relaxed));
        let scale = |value: f32, offset: c_int, size: c_int| {
            ((value + offset as f32) * (65535.0 / size as f32)).round() as i32
        };
        // The offset is relative to the virtual desktop, which the scaled range covers
        let x = scale(x, viewport.offset_x + shift_x, viewport.width);
        let y = scale(y, viewport.offset_y + shift_y, viewport.height);
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        let input = make_mouse_input(flags, x, y, 0);
        if !self.uses_virtual_keyboard_mouse() {
            send_input(input);
        } else if !self
            .vhf
            .move_mouse_to(x.clamp(0, 65535) as u16, y.clamp(0, 65535) as u16)
        {
            self.vhf.send_elsewhere(|| send_input(input));
        }
    }

    fn press_mouse(&mut self, button: c_int, release: bool) {
        let hid_button: u8 = match button {
            1 => 1,
            2 => 3,
            3 => 2,
            4 => 4,
            5 => 5,
            _ => 0,
        };
        let mask = (1u8 << hid_button) >> 1;
        let was_held = self.held_buttons & mask != 0;
        if self.uses_virtual_keyboard_mouse() && hid_button != 0 {
            if release {
                self.held_buttons &= !mask;
            } else {
                self.held_buttons |= mask;
            }
            self.vhf.press_button(hid_button, !release);
            return;
        }
        if was_held {
            // Went up with the virtual mouse
            if release {
                self.held_buttons &= !mask;
            }
            return;
        }
        let (down, up, data) = match button {
            1 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
            2 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
            3 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
            4 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
            _ => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
        };
        let flags = if release { up } else { down };
        send_input(make_mouse_input(flags, 0, 0, data.into()));
        if !release {
            log_press(button);
        }
    }

    fn scroll(&mut self, distance: c_int, horizontal: bool) {
        if self.uses_virtual_keyboard_mouse() {
            let ticks = distance / 120;
            let (wheel, pan) = if horizontal { (0, ticks) } else { (ticks, 0) };
            self.vhf.move_mouse(0, 0, wheel, pan);
            return;
        }
        let flags = if horizontal {
            MOUSEEVENTF_HWHEEL
        } else {
            MOUSEEVENTF_WHEEL
        };
        send_input(make_mouse_input(flags, 0, 0, distance));
    }

    fn select_route(&self, key: u16, flags: u8) -> KeyRoute {
        if let Some(usage) = get_consumer_usage(key)
            && self.vhf.has_consumer_keys()
        {
            return KeyRoute::Consumer(usage);
        }
        let usage = if flags & KEY_FLAG_NON_NORMALIZED != 0 {
            get_scan_usage(unsafe { MapVirtualKeyW(key.into(), MAPVK_VK_TO_VSC_EX) } as u16)
        } else {
            get_key_usage(key)
        };
        if usage == 0 {
            KeyRoute::SendInput
        } else {
            KeyRoute::Key(usage)
        }
    }

    fn press_key(&mut self, key: u16, release: bool, flags: u8) {
        let is_virtual = self.uses_virtual_keyboard_mouse();
        let held = if release {
            self.key_routes.remove(&key)
        } else {
            self.key_routes.get(&key).copied()
        };
        let is_new = !release && held.is_none();
        let route = if is_new && is_virtual {
            let route = self.select_route(key, flags);
            self.key_routes.insert(key, route);
            Some(route)
        } else {
            held
        };
        match route {
            Some(KeyRoute::Suppressed) => return,
            Some(route @ (KeyRoute::Key(usage) | KeyRoute::Consumer(usage))) => {
                // Several virtual keys can be the same physical one, which is down until the last
                // goes up
                let holders = self.key_routes.values().filter(|r| **r == route).count();
                if is_virtual && (is_new && holders == 1 || release && holders == 0) {
                    let is_consumer = matches!(route, KeyRoute::Consumer(_));
                    self.vhf.press_key(usage, is_consumer, !release);
                }
                return;
            }
            Some(KeyRoute::SendInput) | None => {}
        }

        let input = make_key_event(key, release, flags);
        // A release always goes out
        if !is_virtual || release {
            send_input(input);
        } else if !self.vhf.send_elsewhere(|| send_input(input)) && is_new {
            self.key_routes.insert(key, KeyRoute::Suppressed);
        }
    }

    /// Held keys that software must not repeat
    fn repeats_key_natively(&mut self, key: u16) -> bool {
        self.uses_virtual_keyboard_mouse();
        !matches!(self.key_routes.get(&key), None | Some(KeyRoute::SendInput))
    }

    fn type_text(&mut self, text: &str) {
        let send = || {
            for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
                for unit in text.encode_utf16() {
                    send_input(make_key_input(0, unit, flags));
                }
            }
        };
        if self.uses_virtual_keyboard_mouse() {
            self.vhf.send_elsewhere(send);
        } else {
            send();
        }
    }

    fn create_gamepad(&mut self, context: *mut c_void, id: usize, arrival: &Arrival) -> bool {
        self.gamepads[id] = self.create_on_backend(&|| Queue::open(context), id, arrival);
        self.gamepads[id].is_some()
    }

    fn create_on_backend(
        &mut self,
        open_queue: &dyn Fn() -> Queue,
        id: usize,
        arrival: &Arrival,
    ) -> Option<Backend> {
        let settings = settings::get().input;
        let setting = settings.gamepad.to_str();
        let setting = setting.as_str();
        let desired = select_profile(
            setting,
            arrival.kind,
            arrival.capabilities,
            settings.motion_as_ds4,
            settings.touchpad_as_ds4,
        );

        // Games play haptics to the audio function that only this one has
        if setting == "usbip_ds5"
            || (self.has_usbip
                && desired == Some(Profile::DualSense)
                && !matches!(setting, "x360" | "ds4"))
        {
            if usbip::create_gamepad(id, arrival, open_queue) {
                return Some(Backend::Usbip);
            }
            error!("Gamepad {id} could not create the requested DualSense USB/audio controller");
            return None;
        }

        let is_automatic = setting == "auto";
        let is_fallback = is_automatic && !self.vigem.available && self.vhf.available;
        // On ViGEmBus it would lose its pads, grips, motion, battery and haptics
        let is_steam = is_automatic
            && self.vhf.available
            && is_steam_controller(arrival.kind, arrival.capabilities);
        if setting.starts_with("vhf") || is_fallback || is_steam {
            if setting == "vhf_steam" && desired != Some(Profile::SteamController) {
                info!(
                    "Gamepad {id} is not a Steam Controller (2026) client controller (type {}, capabilities {}); vhf_steam is kept for Steam Controllers and this one gets the automatic choice",
                    arrival.kind, arrival.capabilities
                );
            }
            // What the client's controller suggests is a preference, the setting is not
            let is_explicit = !matches!(setting, "vhf" | "auto");
            if self.vhf.available {
                info!(
                    "Gamepad {id} will use the Vibeshine virtual gamepad driver{}",
                    if is_fallback {
                        " (automatic fallback)"
                    } else if is_steam {
                        " (Steam Controller client)"
                    } else {
                        ""
                    }
                );
                if self.vhf.create_gamepad(id, arrival, desired, open_queue) {
                    return Some(Backend::Vhf);
                }
                if desired.is_some() && !is_explicit {
                    warn!(
                        "Gamepad {id} could not get the profile its controller type suggests; retrying with the driver's automatic profile"
                    );
                    if self.vhf.create_gamepad(id, arrival, None, open_queue) {
                        return Some(Backend::Vhf);
                    }
                }
            }
            if is_fallback {
                error!("Gamepad {id} could not be created on the Vibeshine virtual gamepad driver");
                return None;
            }
            if is_explicit && desired.is_some() {
                error!(
                    "Gamepad {id} could not create the requested Vibeshine controller profile; refusing to substitute another profile"
                );
                return None;
            }
            error!(
                "Gamepad {id} could not be created on the Vibeshine virtual gamepad driver; falling back to ViGEmBus"
            );
        }

        let has = |capability| arrival.capabilities & capability != 0;
        let has_motion = has(capabilities::ACCELEROMETER | capabilities::GYROSCOPE);
        let has_touchpad = has(capabilities::TOUCHPAD);
        let (is_ds4, reason) = match (setting, arrival.kind) {
            ("x360", _) => (false, "manual selection"),
            ("ds4", _) => (true, "manual selection"),
            (_, gamepad::TYPE_PLAYSTATION) => (true, "auto-selected by client-reported type"),
            (_, gamepad::TYPE_XBOX) => (false, "auto-selected by client-reported type"),
            _ if settings.motion_as_ds4 && has_motion => {
                (true, "auto-selected by motion sensor presence")
            }
            _ if settings.touchpad_as_ds4 && has_touchpad => {
                (true, "auto-selected by touchpad presence")
            }
            _ => (false, "default"),
        };
        info!(
            "Gamepad {id} will be {} controller ({reason})",
            if is_ds4 { "DualShock 4" } else { "Xbox 360" }
        );
        if is_ds4 {
            for (missing, what) in [
                (!has_motion, "motion sensors active"),
                (!has_touchpad, "a touchpad"),
            ] {
                if missing {
                    warn!(
                        "Gamepad {id} is emulating a DualShock 4 controller, but the client gamepad doesn't have {what}"
                    );
                }
            }
        } else {
            for (unused, what) in [
                (has_motion, "motion sensors, but they are"),
                (has_touchpad, "a touchpad, but it is"),
                (has(capabilities::RGB_LED), "an RGB LED, but it is"),
            ] {
                if unused {
                    warn!(
                        "Gamepad {id} has {what} not usable when emulating an Xbox 360 controller"
                    );
                }
            }
        }
        self.vigem
            .create_gamepad(id, arrival.controller, is_ds4, open_queue())
            .then_some(Backend::Vigem)
    }

    fn remove_gamepad(&mut self, id: usize) {
        match self.gamepads[id].take() {
            Some(Backend::Usbip) => usbip::remove_gamepad(id, true),
            Some(Backend::Vhf) => self.vhf.remove_gamepad(id),
            Some(Backend::Vigem) => self.vigem.remove_gamepad(id),
            None => {}
        }
    }

    fn update_gamepad(&mut self, id: usize, state: &GamepadState) {
        match self.gamepads[id] {
            Some(Backend::Usbip) => usbip::update_gamepad(id, state),
            Some(Backend::Vhf) => self.vhf.update_gamepad(id, state),
            Some(Backend::Vigem) => {
                let back_is_touchpad = state.buttons & buttons::BACK != 0 && {
                    let settings = settings::get().input;
                    settings.gamepad.to_bytes() == b"ds4" && settings.ds4_back_as_touchpad_click
                };
                self.vigem.update_gamepad(id, state, back_is_touchpad);
            }
            None => {}
        }
    }

    fn touch_gamepad(&mut self, id: usize, touch: &gamepad::Touch) {
        match self.gamepads[id] {
            Some(Backend::Usbip) => usbip::touch_gamepad(id, touch),
            Some(Backend::Vhf) => self.vhf.touch_gamepad(id, touch),
            Some(Backend::Vigem) => self.vigem.touch_gamepad(id, touch),
            None => {}
        }
    }

    fn move_gamepad(&mut self, id: usize, kind: MotionKind, motion: [f32; 3]) {
        match self.gamepads[id] {
            Some(Backend::Usbip) => usbip::move_gamepad(id, kind, motion),
            Some(Backend::Vhf) => self.vhf.move_gamepad(id, kind, motion),
            Some(Backend::Vigem) => self.vigem.move_gamepad(id, kind, motion),
            None => {}
        }
    }

    fn report_battery(&mut self, id: usize, state: u8, percentage: u8) {
        match self.gamepads[id] {
            Some(Backend::Usbip) => usbip::report_battery(id, state, percentage),
            Some(Backend::Vhf) => self.vhf.report_battery(id, state, percentage),
            Some(Backend::Vigem) => self.vigem.report_battery(id, state, percentage),
            None => {}
        }
    }
}

fn make_key_event(key: u16, release: bool, flags: u8) -> INPUT {
    let virtual_key = VIRTUAL_KEY(key);
    let scan = if flags & KEY_FLAG_NON_NORMALIZED == 0 {
        SCAN_CODES[usize::from(key & 0xFF)].into()
    } else if settings::get().input.always_send_scancodes
        && ![VK_LWIN, VK_RWIN, VK_PAUSE].contains(&virtual_key)
    {
        // Right only if the client and the host have the same layout, but closer than US English
        unsafe { MapVirtualKeyW(key.into(), MAPVK_VK_TO_VSC) as u16 }
    } else {
        0
    };
    // Games can want scan codes
    let (key, mut event_flags) = if scan == 0 {
        (key, KEYBD_EVENT_FLAGS(0))
    } else {
        (0, KEYEVENTF_SCANCODE)
    };
    // https://docs.microsoft.com/en-us/windows/win32/inputdev/about-keyboard-input#keystroke-message-flags
    if [
        VK_LWIN,
        VK_RWIN,
        VK_RMENU,
        VK_RCONTROL,
        VK_INSERT,
        VK_DELETE,
        VK_HOME,
        VK_END,
        VK_PRIOR,
        VK_NEXT,
        VK_UP,
        VK_DOWN,
        VK_LEFT,
        VK_RIGHT,
        VK_DIVIDE,
        VK_APPS,
    ]
    .contains(&virtual_key)
    {
        event_flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if release {
        event_flags |= KEYEVENTF_KEYUP;
    }
    make_key_input(key, scan, event_flags)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_init(host: *const Host) {
    let host = HOST.get_or_init(|| unsafe { ptr::read(host) });
    *INJECTOR.lock().unwrap() = Some(Injector::new());
    super::init(Platform {
        run: host.run,
        move_mouse,
        move_mouse_to,
        press_mouse,
        scroll,
        requires_scroll_ticks,
        press_key,
        repeats_key_natively,
        type_text,
        switch_display: host.switch_display,
        toggle_cursor: host.toggle_cursor,
        create_gamepad,
        update_gamepad,
        remove_gamepad,
        touch_gamepad,
        move_gamepad,
        report_gamepad_battery,
        set_gamepad_attributes,
        touch,
        trackpad,
        view_geometry: host.view_geometry,
        free_context,
    });
}

/// Called once the task pool has stopped
#[unsafe(no_mangle)]
extern "C" fn rust_input_deinit() {
    let injector = INJECTOR.lock().unwrap().take();
    drop(injector);
    for id in 0..GAMEPADS {
        usbip::remove_gamepad(id, false);
    }
}

/// Whether some driver can provide a virtual controller, with what is missing in the log
#[unsafe(no_mangle)]
extern "C" fn rust_input_probe_gamepads() -> bool {
    let mut any = false;
    with_injector(|injector| {
        let (vigem, vhf) = (injector.vigem.available, injector.vhf.available);
        any = vigem || vhf || injector.has_usbip;
        let vigem_missing = (vigem, "gamepads.vigem-not-available");
        let vhf_missing = (vhf, "gamepads.vhf-not-available");
        for (name, (available, reason)) in [
            ("auto", (vigem || vhf, vigem_missing.1)),
            ("x360", vigem_missing),
            ("ds4", vigem_missing),
            ("vhf", vhf_missing),
            ("vhf_xbox", vhf_missing),
            ("vhf_xbox_one", vhf_missing),
            ("vhf_ds4", vhf_missing),
            ("vhf_ds5", vhf_missing),
            (
                "usbip_ds5",
                (injector.has_usbip, "gamepads.usbip-not-available"),
            ),
            ("vhf_switch", vhf_missing),
            ("vhf_steam", vhf_missing),
        ] {
            if available {
                continue;
            }
            // Nothing is amiss when another driver provides the controllers
            if any {
                debug!("Gamepad {name} is unavailable ({reason})");
            } else {
                warn!("Gamepad {name} is disabled due to {reason}");
            }
        }
    });
    any
}

/// The input that the client may send, as platform_caps
#[unsafe(no_mangle)]
extern "C" fn rust_input_get_capabilities() -> u32 {
    const PEN_TOUCH: u32 = 0x01;
    const CONTROLLER_TOUCH: u32 = 0x02;
    const TRACKPAD: u32 = 0x10;
    let settings = settings::get().input;
    let mut capabilities = 0;
    if !matches!(
        settings.gamepad.to_bytes(),
        b"x360" | b"vhf_xbox" | b"vhf_xbox_one" | b"vhf_switch"
    ) {
        capabilities |= CONTROLLER_TOUCH;
    }
    if pointer::supports_trackpad() {
        capabilities |= TRACKPAD;
    }
    if !pointer::supports_touch() {
        warn!("Touch input requires Windows 10 1809 or later");
    } else if settings.native_pen_touch {
        capabilities |= PEN_TOUCH;
    }
    capabilities
}

/// Opens the driver: its package can be there without a working device
#[unsafe(no_mangle)]
extern "C" fn rust_input_has_gamepad_driver() -> bool {
    Client::connect().is_ok_and(|client| client.has_profiles())
}

extern "C" fn move_mouse(dx: c_int, dy: c_int) {
    with_injector(|injector| injector.move_mouse(dx, dy));
}

unsafe extern "C" fn move_mouse_to(viewport: *const Viewport, x: f32, y: f32) {
    with_injector(|injector| injector.move_mouse_to(unsafe { &*viewport }, x, y));
}

extern "C" fn press_mouse(button: c_int, release: bool) {
    with_injector(|injector| injector.press_mouse(button, release));
}

extern "C" fn scroll(distance: c_int, horizontal: bool) {
    with_injector(|injector| injector.scroll(distance, horizontal));
}

extern "C" fn requires_scroll_ticks() -> bool {
    let mut required = false;
    with_injector(|injector| required = injector.uses_virtual_keyboard_mouse());
    required
}

extern "C" fn press_key(key: u16, release: bool, flags: u8) {
    with_injector(|injector| injector.press_key(key, release, flags));
}

extern "C" fn repeats_key_natively(key: u16) -> bool {
    let mut repeats = false;
    with_injector(|injector| repeats = injector.repeats_key_natively(key));
    repeats
}

unsafe extern "C" fn type_text(text: *const u8, length: usize) {
    if let Ok(text) = str::from_utf8(unsafe { std::slice::from_raw_parts(text, length) }) {
        with_injector(|injector| injector.type_text(text));
    }
}

unsafe extern "C" fn create_gamepad(
    context: *mut c_void,
    id: c_int,
    controller: u8,
    kind: u8,
    capabilities: u16,
    _supported_buttons: u32,
    persist: bool,
    speaker_owner: u64,
) -> bool {
    let arrival = Arrival {
        controller: controller.into(),
        kind,
        capabilities,
        persist,
        speaker_owner,
    };
    let mut created = false;
    with_injector(|injector| {
        created = injector.create_gamepad(context, id as usize, &arrival);
    });
    created
}

unsafe extern "C" fn update_gamepad(id: c_int, state: *const GamepadState) {
    with_injector(|injector| injector.update_gamepad(id as usize, unsafe { &*state }));
}

extern "C" fn remove_gamepad(id: c_int) {
    with_injector(|injector| injector.remove_gamepad(id as usize));
}

extern "C" fn touch_gamepad(
    id: c_int,
    _controller: u8,
    event_type: u8,
    pointer_id: u32,
    x: f32,
    y: f32,
    pressure: f32,
    touchpad: u8,
) {
    let touch = gamepad::Touch {
        touchpad,
        event_type,
        pointer_id,
        x,
        y,
        pressure,
    };
    with_injector(|injector| injector.touch_gamepad(id as usize, &touch));
}

extern "C" fn move_gamepad(id: c_int, _controller: u8, motion_type: u8, x: f32, y: f32, z: f32) {
    if let Some(kind) = MotionKind::parse(motion_type) {
        with_injector(|injector| injector.move_gamepad(id as usize, kind, [x, y, z]));
    }
}

extern "C" fn report_gamepad_battery(id: c_int, _controller: u8, state: u8, percentage: u8) {
    with_injector(|injector| injector.report_battery(id as usize, state, percentage));
}

unsafe extern "C" fn set_gamepad_attributes(attributes: *const SteamAttributes) {
    let attributes = unsafe { &*attributes };
    let id = attributes.id as usize;
    with_injector(|injector| {
        if injector.gamepads[id] == Some(Backend::Vhf) {
            injector.vhf.set_attributes(id, attributes);
        }
    });
}

unsafe extern "C" fn touch(
    context: *mut c_void,
    pen: bool,
    viewport: *const Viewport,
    contact: *const Contact,
) {
    let context = context as usize;
    let (viewport, contact) = unsafe { (&*viewport, &*contact) };
    with_injector(|injector| {
        let devices = injector.pointers.entry(context).or_default();
        if pen {
            devices.pen(context, viewport, contact);
        } else {
            devices.touch(context, viewport, contact);
        }
    });
}

unsafe extern "C" fn trackpad(context: *mut c_void, trackpad: *const Trackpad) {
    let trackpad = unsafe { &*trackpad };
    with_injector(|injector| {
        injector
            .pointers
            .entry(context as usize)
            .or_default()
            .trackpad(trackpad);
    });
}

unsafe extern "C" fn free_context(context: *mut c_void) {
    with_injector(|injector| {
        injector.pointers.remove(&(context as usize));
    });
    unsafe { (host().free_context)(context) };
}
