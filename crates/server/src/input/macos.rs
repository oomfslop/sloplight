//! Keyboard and mouse input through Quartz events

use std::ffi::{c_int, c_void};
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use objc2_core_foundation::{
    CFNumber, CFPreferencesCopyValue, CFRetained, CFString, CGPoint, kCFPreferencesAnyApplication,
    kCFPreferencesAnyHost, kCFPreferencesCurrentUser,
};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode,
    CGDisplayPixelsHigh, CGDisplayPixelsWide, CGEvent, CGEventField, CGEventFlags, CGEventSource,
    CGEventSourceStateID, CGEventTapLocation, CGEventType, CGMouseButton, CGScrollEventUnit,
    CGWarpMouseCursorPosition,
};

use super::gamepad::{Arrival, MotionKind, Touch};
use super::{Contact, GamepadState, SteamAttributes, Trackpad, Viewport};
use crate::macos::capture::find_display;
use crate::settings;

const DEFAULT_SCROLL_SCALING: f64 = 0.3125;
const DEFAULT_SCROLL_LINES_PER_DETENT: f64 = 5.0;

const SHIFT: u16 = 0x38;
const RIGHT_SHIFT: u16 = 0x3C;
const COMMAND: u16 = 0x37;
const RIGHT_COMMAND: u16 = 0x36;
const OPTION: u16 = 0x3A;
const RIGHT_OPTION: u16 = 0x3D;
const CONTROL: u16 = 0x3B;
const RIGHT_CONTROL: u16 = 0x3E;

pub struct Injector {
    display: CGDirectDisplayID,
    display_scaling: f64,
    source: Option<CFRetained<CGEventSource>>,
    keyboard_source: Option<CFRetained<CGEventSource>>,
    modifiers: CGEventFlags,
    mouse_event: Option<CFRetained<CGEvent>>,
    scroll_lines_per_detent: i64,
    /// By CGMouseButton, as are the last clicks: the last press and release
    pressed: [bool; 3],
    last_clicks: [[Option<Instant>; 2]; 3],
}

unsafe impl Send for Injector {}

impl Injector {
    pub fn new() -> Injector {
        let display = find_display(&settings::get_active_output().to_str());
        // Input coordinates are based on the virtual resolution not the physical, so we need the scaling factor
        let display_scaling = CGDisplayCopyDisplayMode(display).map_or(1.0, |mode| {
            CGDisplayPixelsWide(display) as f64 / CGDisplayMode::pixel_width(Some(&mode)) as f64
        });
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
        let (scroll_scaling, scroll_lines_per_detent) = get_scroll_speed();
        debug!(
            "macOS scroll speed: com.apple.scrollwheel.scaling={scroll_scaling}, lines per detent={scroll_lines_per_detent}, pixels per line={}",
            CGEventSource::pixels_per_line(source.as_deref())
        );
        debug!(
            "Display {display}, pixel dimension: {}x{}",
            CGDisplayPixelsWide(display),
            CGDisplayPixelsHigh(display)
        );
        Injector {
            display,
            display_scaling,
            keyboard_source: CGEventSource::new(CGEventSourceStateID::Private),
            modifiers: CGEventFlags(0),
            mouse_event: CGEvent::new(source.as_deref()),
            source,
            scroll_lines_per_detent,
            pressed: [false; 3],
            last_clicks: [[None; 2]; 3],
        }
    }

    pub fn press_key(&mut self, vk: u16, release: bool, _flags: u8) {
        let key = get_key_code(vk);
        debug!(
            "got keycode: {vk:#x}, translated to: {:#x}, release: {release}",
            key.map_or(-1, i32::from)
        );
        let Some(key) = key else {
            return;
        };
        let event = CGEvent::new_keyboard_event(self.keyboard_source.as_deref(), key, !release);
        let Some(event) = event.as_deref() else {
            return;
        };
        if let Some((generic, device, all_devices)) = get_modifier_flags(key) {
            CGEvent::set_integer_value_field(
                Some(event),
                CGEventField::KeyboardEventKeycode,
                key.into(),
            );
            if release {
                self.modifiers.0 &= !device;
                if self.modifiers.0 & all_devices == 0 {
                    self.modifiers.0 &= !generic.0;
                }
            } else {
                self.modifiers.0 |= generic.0 | device;
            }
            CGEvent::set_type(Some(event), CGEventType::FlagsChanged);
        } else {
            CGEvent::set_type(
                Some(event),
                if release {
                    CGEventType::KeyUp
                } else {
                    CGEventType::KeyDown
                },
            );
        }
        CGEvent::set_flags(Some(event), self.modifiers);
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(event));
    }

    fn get_mouse_location(&self) -> CGPoint {
        // Creating a new event every time to avoid any reuse risk
        CGEvent::location(CGEvent::new(self.source.as_deref()).as_deref())
    }

    fn post_mouse(
        &self,
        button: CGMouseButton,
        event_type: CGEventType,
        location: CGPoint,
        previous: CGPoint,
        click_count: i64,
    ) {
        debug!(
            "mouse_event: {}, type: {}, location:{}:{} click_count: {click_count}",
            button.0, event_type.0, location.x, location.y
        );
        let event = self.mouse_event.as_deref();
        let bounds = CGDisplayBounds(self.display);
        let clamp = |value: f64, origin: f64, size: f64| value.min(origin + size - 1.0).max(origin);
        let clamped = CGPoint {
            x: clamp(location.x, bounds.origin.x, bounds.size.width),
            y: clamp(location.y, bounds.origin.y, bounds.size.height),
        };
        CGEvent::set_type(event, event_type);
        CGEvent::set_location(event, clamped);
        CGEvent::set_integer_value_field(
            event,
            CGEventField::MouseEventButtonNumber,
            button.0.into(),
        );
        CGEvent::set_integer_value_field(event, CGEventField::MouseEventClickState, click_count);

        // Include deltas so some 3D applications can consume changes (game cameras, etc)
        CGEvent::set_double_value_field(
            event,
            CGEventField::MouseEventDeltaX,
            location.x - previous.x,
        );
        CGEvent::set_double_value_field(
            event,
            CGEventField::MouseEventDeltaY,
            location.y - previous.y,
        );

        // Inject modifier flags into mouse events so that shift+click and similar combinations work correctly.
        CGEvent::set_flags(event, self.modifiers);
        CGEvent::post(CGEventTapLocation::HIDEventTap, event);
        // For why this is here, see:
        // https://stackoverflow.com/questions/15194409/simulated-mouseevent-not-working-properly-osx
        CGWarpMouseCursorPosition(clamped);
    }

    pub fn move_mouse(&self, dx: c_int, dy: c_int) {
        let current = self.get_mouse_location();
        let location = CGPoint {
            x: current.x + f64::from(dx),
            y: current.y + f64::from(dy),
        };
        self.post_move(location, current);
    }

    pub fn move_mouse_to(&self, _viewport: &Viewport, x: f32, y: f32) {
        let origin = CGDisplayBounds(self.display).origin;
        let location = CGPoint {
            x: origin.x + f64::from(x) * self.display_scaling,
            y: origin.y + f64::from(y) * self.display_scaling,
        };
        self.post_move(location, self.get_mouse_location());
    }

    fn post_move(&self, location: CGPoint, previous: CGPoint) {
        let event_type = match self.pressed {
            [true, ..] => CGEventType::LeftMouseDragged,
            [_, true, _] => CGEventType::OtherMouseDragged,
            [.., true] => CGEventType::RightMouseDragged,
            _ => CGEventType::MouseMoved,
        };
        self.post_mouse(CGMouseButton::Left, event_type, location, previous, 0);
    }

    pub fn press_mouse(&mut self, button: c_int, release: bool) {
        let (button, down, up) = match button {
            1 => (
                CGMouseButton::Left,
                CGEventType::LeftMouseDown,
                CGEventType::LeftMouseUp,
            ),
            2 => (
                CGMouseButton::Center,
                CGEventType::OtherMouseDown,
                CGEventType::OtherMouseUp,
            ),
            3 => (
                CGMouseButton::Right,
                CGEventType::RightMouseDown,
                CGEventType::RightMouseUp,
            ),
            _ => {
                warn!("Unsupported mouse button for MacOS: {button}");
                return;
            }
        };
        let index = button.0 as usize;
        self.pressed[index] = !release;
        let now = Instant::now();
        let last = self.last_clicks[index][usize::from(release)].replace(now);
        let is_double = last.is_some_and(|last| now < last + Duration::from_millis(500));
        let location = self.get_mouse_location();
        self.post_mouse(
            button,
            if release { up } else { down },
            location,
            location,
            if is_double { 2 } else { 1 },
        );
    }

    pub fn scroll(&self, distance: c_int, horizontal: bool) {
        let pixels_per_line = match CGEventSource::pixels_per_line(self.source.as_deref()) {
            pixels if pixels > 0.0 => ((pixels + 0.5) as i64).max(1),
            _ => 10,
        };
        const WHEEL_DELTA: i64 = 120;
        let pixels = (i64::from(distance) * pixels_per_line * self.scroll_lines_per_detent
            / WHEEL_DELTA) as i32;
        if pixels == 0 {
            return;
        }
        let (vertical, horizontal) = if horizontal { (0, pixels) } else { (pixels, 0) };
        let event = CGEvent::new_scroll_wheel_event2(
            self.source.as_deref(),
            CGScrollEventUnit::Pixel,
            2,
            vertical,
            horizontal,
            0,
        );
        let Some(event) = event.as_deref() else {
            return;
        };
        CGEvent::set_integer_value_field(
            Some(event),
            CGEventField::ScrollWheelEventIsContinuous,
            1,
        );
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
    }

    pub fn requires_scroll_ticks(&self) -> bool {
        false
    }

    pub fn repeats_key_natively(&self, _key: u16) -> bool {
        false
    }

    pub fn type_text(&self, _text: &str) {
        info!("unicode: Unicode input not yet implemented for MacOS.");
    }

    pub fn create_gamepad(&self, _context: *mut c_void, _id: usize, _arrival: &Arrival) -> bool {
        info!("alloc_gamepad: Gamepad not yet implemented for MacOS.");
        false
    }

    pub fn update_gamepad(&self, _id: usize, _state: &GamepadState) {}

    pub fn remove_gamepad(&self, _id: usize) {}

    pub fn touch_gamepad(&self, _id: usize, _touch: &Touch) {}

    pub fn move_gamepad(&self, _id: usize, _kind: MotionKind, _motion: [f32; 3]) {}

    pub fn report_battery(&self, _id: usize, _state: u8, _percentage: u8) {}

    pub fn set_attributes(&self, _id: usize, _attributes: &SteamAttributes) {}

    pub fn touch(&self, _context: usize, _pen: bool, _viewport: &Viewport, _contact: &Contact) {}

    pub fn trackpad(&self, _context: usize, _trackpad: &Trackpad) {}
}

/// Whether some driver can provide a virtual controller
#[unsafe(no_mangle)]
extern "C" fn rust_input_probe_gamepads() -> bool {
    false
}

/// The input that the client may send, as platform_caps
#[unsafe(no_mangle)]
extern "C" fn rust_input_get_capabilities() -> u32 {
    0
}

/// The slider's position and the lines a wheel detent scrolls for it
fn get_scroll_speed() -> (f64, i64) {
    let value = unsafe {
        CFPreferencesCopyValue(
            &CFString::from_static_str("com.apple.scrollwheel.scaling"),
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        )
    };
    let scaling = value
        .and_then(|value| {
            value
                .downcast_ref::<CFNumber>()
                .and_then(CFNumber::as_f64)
                .or_else(|| value.downcast_ref::<CFString>().map(CFString::double_value))
        })
        .filter(|scaling| scaling.is_finite())
        .unwrap_or(DEFAULT_SCROLL_SCALING);

    // com.apple.scrollwheel.scaling stores the Mouse scroll speed slider position, not
    // the scroll multiplier itself. The slider is 0..1 and Apple's default is 0.3125,
    // so anchor 0 at one line per wheel detent and 0.3125 at five lines.
    let lines_per_scaling = (DEFAULT_SCROLL_LINES_PER_DETENT - 1.0) / DEFAULT_SCROLL_SCALING;
    let lines = (1.0 + scaling.clamp(0.0, 1.0) * lines_per_scaling).ceil() as i64;
    (scaling, lines.max(1))
}

/// The generic flag, the key's own one (NX_DEVICE*KEYMASK) and those of both its sides
fn get_modifier_flags(key: u16) -> Option<(CGEventFlags, u64, u64)> {
    Some(match key {
        SHIFT => (CGEventFlags::MaskShift, 0x02, 0x06),
        RIGHT_SHIFT => (CGEventFlags::MaskShift, 0x04, 0x06),
        COMMAND => (CGEventFlags::MaskCommand, 0x08, 0x18),
        RIGHT_COMMAND => (CGEventFlags::MaskCommand, 0x10, 0x18),
        OPTION => (CGEventFlags::MaskAlternate, 0x20, 0x60),
        RIGHT_OPTION => (CGEventFlags::MaskAlternate, 0x40, 0x60),
        CONTROL => (CGEventFlags::MaskControl, 0x0001, 0x2001),
        RIGHT_CONTROL => (CGEventFlags::MaskControl, 0x2000, 0x2001),
        _ => return None,
    })
}

/// The Mac virtual key code of a Windows one
fn get_key_code(vk: u16) -> Option<u16> {
    Some(match vk {
        0x08 => 0x33,   // VKEY_BACK, kVK_Delete
        0x09 => 0x30,   // VKEY_TAB, kVK_Tab
        0x0A => 0x21e4, // VKEY_BACKTAB
        0x0C => 0x47,   // VKEY_CLEAR, kVK_ANSI_KeypadClear
        0x0D => 0x24,   // VKEY_RETURN, kVK_Return
        0x10 => 0x38,   // VKEY_SHIFT, kVK_Shift
        0x11 => 0x3b,   // VKEY_CONTROL, kVK_Control
        0x12 => 0x3a,   // VKEY_MENU, kVK_Option
        0x14 => 0x39,   // VKEY_CAPITAL, kVK_CapsLock
        0x15 => 0x68,   // VKEY_KANA, kVK_JIS_Kana
        0x1B => 0x35,   // VKEY_ESCAPE, kVK_Escape
        0x20 => 0x31,   // VKEY_SPACE, kVK_Space
        0x21 => 0x74,   // VKEY_PRIOR, kVK_PageUp
        0x22 => 0x79,   // VKEY_NEXT, kVK_PageDown
        0x23 => 0x77,   // VKEY_END, kVK_End
        0x24 => 0x73,   // VKEY_HOME, kVK_Home
        0x25 => 0x7b,   // VKEY_LEFT, kVK_LeftArrow
        0x26 => 0x7e,   // VKEY_UP, kVK_UpArrow
        0x27 => 0x7c,   // VKEY_RIGHT, kVK_RightArrow
        0x28 => 0x7d,   // VKEY_DOWN, kVK_DownArrow
        0x2D => 0x72,   // VKEY_INSERT, kVK_Help
        0x2E => 0x75,   // VKEY_DELETE, kVK_ForwardDelete
        0x2F => 0x72,   // VKEY_HELP, kVK_Help
        0x30 => 0x1d,   // VKEY_0, kVK_ANSI_0
        0x31 => 0x12,   // VKEY_1, kVK_ANSI_1
        0x32 => 0x13,   // VKEY_2, kVK_ANSI_2
        0x33 => 0x14,   // VKEY_3, kVK_ANSI_3
        0x34 => 0x15,   // VKEY_4, kVK_ANSI_4
        0x35 => 0x17,   // VKEY_5, kVK_ANSI_5
        0x36 => 0x16,   // VKEY_6, kVK_ANSI_6
        0x37 => 0x1a,   // VKEY_7, kVK_ANSI_7
        0x38 => 0x1c,   // VKEY_8, kVK_ANSI_8
        0x39 => 0x19,   // VKEY_9, kVK_ANSI_9
        0x41 => 0x00,   // VKEY_A, kVK_ANSI_A
        0x42 => 0x0b,   // VKEY_B, kVK_ANSI_B
        0x43 => 0x08,   // VKEY_C, kVK_ANSI_C
        0x44 => 0x02,   // VKEY_D, kVK_ANSI_D
        0x45 => 0x0e,   // VKEY_E, kVK_ANSI_E
        0x46 => 0x03,   // VKEY_F, kVK_ANSI_F
        0x47 => 0x05,   // VKEY_G, kVK_ANSI_G
        0x48 => 0x04,   // VKEY_H, kVK_ANSI_H
        0x49 => 0x22,   // VKEY_I, kVK_ANSI_I
        0x4A => 0x26,   // VKEY_J, kVK_ANSI_J
        0x4B => 0x28,   // VKEY_K, kVK_ANSI_K
        0x4C => 0x25,   // VKEY_L, kVK_ANSI_L
        0x4D => 0x2e,   // VKEY_M, kVK_ANSI_M
        0x4E => 0x2d,   // VKEY_N, kVK_ANSI_N
        0x4F => 0x1f,   // VKEY_O, kVK_ANSI_O
        0x50 => 0x23,   // VKEY_P, kVK_ANSI_P
        0x51 => 0x0c,   // VKEY_Q, kVK_ANSI_Q
        0x52 => 0x0f,   // VKEY_R, kVK_ANSI_R
        0x53 => 0x01,   // VKEY_S, kVK_ANSI_S
        0x54 => 0x11,   // VKEY_T, kVK_ANSI_T
        0x55 => 0x20,   // VKEY_U, kVK_ANSI_U
        0x56 => 0x09,   // VKEY_V, kVK_ANSI_V
        0x57 => 0x0d,   // VKEY_W, kVK_ANSI_W
        0x58 => 0x07,   // VKEY_X, kVK_ANSI_X
        0x59 => 0x10,   // VKEY_Y, kVK_ANSI_Y
        0x5A => 0x06,   // VKEY_Z, kVK_ANSI_Z
        0x5B => 0x37,   // VKEY_LWIN, kVK_Command
        0x5C => 0x36,   // VKEY_RWIN, kVK_RightCommand
        0x5D => 0x36,   // VKEY_APPS, kVK_RightCommand
        0x60 => 0x52,   // VKEY_NUMPAD0, kVK_ANSI_Keypad0
        0x61 => 0x53,   // VKEY_NUMPAD1, kVK_ANSI_Keypad1
        0x62 => 0x54,   // VKEY_NUMPAD2, kVK_ANSI_Keypad2
        0x63 => 0x55,   // VKEY_NUMPAD3, kVK_ANSI_Keypad3
        0x64 => 0x56,   // VKEY_NUMPAD4, kVK_ANSI_Keypad4
        0x65 => 0x57,   // VKEY_NUMPAD5, kVK_ANSI_Keypad5
        0x66 => 0x58,   // VKEY_NUMPAD6, kVK_ANSI_Keypad6
        0x67 => 0x59,   // VKEY_NUMPAD7, kVK_ANSI_Keypad7
        0x68 => 0x5b,   // VKEY_NUMPAD8, kVK_ANSI_Keypad8
        0x69 => 0x5c,   // VKEY_NUMPAD9, kVK_ANSI_Keypad9
        0x6A => 0x43,   // VKEY_MULTIPLY, kVK_ANSI_KeypadMultiply
        0x6B => 0x45,   // VKEY_ADD, kVK_ANSI_KeypadPlus
        0x6D => 0x4e,   // VKEY_SUBTRACT, kVK_ANSI_KeypadMinus
        0x6E => 0x41,   // VKEY_DECIMAL, kVK_ANSI_KeypadDecimal
        0x6F => 0x4b,   // VKEY_DIVIDE, kVK_ANSI_KeypadDivide
        0x70 => 0x7a,   // VKEY_F1, kVK_F1
        0x71 => 0x78,   // VKEY_F2, kVK_F2
        0x72 => 0x63,   // VKEY_F3, kVK_F3
        0x73 => 0x76,   // VKEY_F4, kVK_F4
        0x74 => 0x60,   // VKEY_F5, kVK_F5
        0x75 => 0x61,   // VKEY_F6, kVK_F6
        0x76 => 0x62,   // VKEY_F7, kVK_F7
        0x77 => 0x64,   // VKEY_F8, kVK_F8
        0x78 => 0x65,   // VKEY_F9, kVK_F9
        0x79 => 0x6d,   // VKEY_F10, kVK_F10
        0x7A => 0x67,   // VKEY_F11, kVK_F11
        0x7B => 0x6f,   // VKEY_F12, kVK_F12
        0x7C => 0x69,   // VKEY_F13, kVK_F13
        0x7D => 0x6b,   // VKEY_F14, kVK_F14
        0x7E => 0x71,   // VKEY_F15, kVK_F15
        0x7F => 0x6a,   // VKEY_F16, kVK_F16
        0x80 => 0x40,   // VKEY_F17, kVK_F17
        0x81 => 0x4f,   // VKEY_F18, kVK_F18
        0x82 => 0x50,   // VKEY_F19, kVK_F19
        0x83 => 0x5a,   // VKEY_F20, kVK_F20
        0xA0 => 0x38,   // VKEY_LSHIFT, kVK_Shift
        0xA1 => 0x3c,   // VKEY_RSHIFT, kVK_RightShift
        0xA2 => 0x3b,   // VKEY_LCONTROL, kVK_Control
        0xA3 => 0x3e,   // VKEY_RCONTROL, kVK_RightControl
        0xA4 => 0x3a,   // VKEY_LMENU, kVK_Option
        0xA5 => 0x3d,   // VKEY_RMENU, kVK_RightOption
        0xBA => 0x29,   // VKEY_OEM_1, kVK_ANSI_Semicolon
        0xBB => 0x18,   // VKEY_OEM_PLUS, kVK_ANSI_Equal
        0xBC => 0x2b,   // VKEY_OEM_COMMA, kVK_ANSI_Comma
        0xBD => 0x1b,   // VKEY_OEM_MINUS, kVK_ANSI_Minus
        0xBE => 0x2f,   // VKEY_OEM_PERIOD, kVK_ANSI_Period
        0xBF => 0x2c,   // VKEY_OEM_2, kVK_ANSI_Slash
        0xC0 => 0x32,   // VKEY_OEM_3, kVK_ANSI_Grave
        0xDB => 0x21,   // VKEY_OEM_4, kVK_ANSI_LeftBracket
        0xDC => 0x2a,   // VKEY_OEM_5, kVK_ANSI_Backslash
        0xDD => 0x1e,   // VKEY_OEM_6, kVK_ANSI_RightBracket
        0xDE => 0x27,   // VKEY_OEM_7, kVK_ANSI_Quote
        0xFE => 0x47,   // VKEY_OEM_CLEAR, kVK_ANSI_KeypadClear
        _ => return None,
    })
}
