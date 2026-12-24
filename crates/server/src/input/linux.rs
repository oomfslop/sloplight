//! Injects input into Linux through virtual devices

use std::collections::HashMap;
use std::env;
use std::ffi::{c_int, c_void};
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, pipe};
use std::thread::{self, JoinHandle};

use log::{info, trace, warn};

use super::feedback::Queue;
use super::gamepad::{self, Arrival, MotionKind, Touch, buttons, capabilities};
use super::injector::with_injector;
use super::playstation::{self, Playstation};
use super::touch::Touchscreen;
use super::uinput::{Joypad, Keyboard, Mouse, Pen};
use super::{Contact, GAMEPADS, GamepadState, SteamAttributes, Trackpad, Viewport};
use crate::settings;

/// udev rules, the output mapping helper and compositors know the devices by these names
pub fn name_device(base: &str) -> String {
    let seat = env::var("XDG_SEAT").unwrap_or_default();
    match seat.as_str() {
        "" | "seat0" => base.to_owned(),
        seat => format!("{base} ({seat})"),
    }
}

/// A device's thread, which has to return once its pipe hangs up
pub struct Worker {
    stop: Option<PipeWriter>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn spawn(run: impl FnOnce(PipeReader) + Send + 'static) -> io::Result<Worker> {
        let (receive, stop) = pipe()?;
        let thread = thread::Builder::new().spawn(move || run(receive))?;
        Ok(Worker {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Of one client: each sends its own contacts
#[derive(Default)]
pub struct Pointers {
    touchscreen: Option<Touchscreen>,
    pen: Option<Pen>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    XboxOne,
    SwitchPro,
    DualShock4,
    DualSense,
}

enum Gamepad {
    Joypad(Joypad),
    Playstation(Playstation),
}

pub struct Injector {
    mouse: Option<Mouse>,
    keyboard: Option<Keyboard>,
    gamepads: [Option<Gamepad>; GAMEPADS],
    /// Of clients, by their context
    pub pointers: HashMap<usize, Pointers>,
}

fn accept<T>(created: io::Result<T>, what: &str) -> Option<T> {
    created
        .inspect_err(|e| warn!("Unable to create virtual {what}: {e}"))
        .ok()
}

/// Called when a session starts, for the compositor to know the devices before the first contact
pub fn open_pointers(context: *mut c_void) {
    let pointers = Pointers {
        touchscreen: accept(Touchscreen::create(), "touch screen"),
        pen: accept(Pen::create(), "pen tablet"),
    };
    with_injector(|injector| {
        injector.pointers.insert(context as usize, pointers);
    });
}

impl Injector {
    pub fn new() -> Injector {
        Injector {
            mouse: accept(Mouse::create(), "mouse"),
            keyboard: accept(Keyboard::create(), "keyboard"),
            gamepads: Default::default(),
            pointers: HashMap::new(),
        }
    }

    pub fn move_mouse(&mut self, dx: c_int, dy: c_int) {
        if let Some(mouse) = &mut self.mouse {
            mouse.move_by(dx, dy);
        }
    }

    pub fn move_mouse_to(&mut self, viewport: &Viewport, x: f32, y: f32) {
        if let Some(mouse) = &mut self.mouse {
            mouse.move_to(x, y, viewport.width, viewport.height);
        }
    }

    pub fn press_mouse(&mut self, button: c_int, release: bool) {
        if let Some(mouse) = &mut self.mouse {
            mouse.press(button, release);
        }
    }

    pub fn scroll(&mut self, distance: c_int, horizontal: bool) {
        if let Some(mouse) = &mut self.mouse {
            mouse.scroll(distance, horizontal);
        }
    }

    pub fn requires_scroll_ticks(&self) -> bool {
        false
    }

    pub fn press_key(&mut self, key: u16, release: bool, _flags: u8) {
        if let Some(keyboard) = &mut self.keyboard {
            keyboard.press(key, release);
        }
    }

    pub fn repeats_key_natively(&self, _key: u16) -> bool {
        false
    }

    /// Through the Unicode entry of GTK and IBus: Ctrl+Shift+U, the code point, releasing both
    pub fn type_text(&mut self, text: &str) {
        const LEFT_SHIFT: u16 = 0xA0;
        const LEFT_CONTROL: u16 = 0xA2;
        let Some(keyboard) = &mut self.keyboard else {
            return;
        };
        for c in text.chars() {
            let code_point = format!("{:X}", u32::from(c));
            trace!("Unicode, typing U+{code_point}");
            keyboard.press(LEFT_CONTROL, false);
            keyboard.press(LEFT_SHIFT, false);
            // The virtual keys of digits and letters are their uppercase ASCII
            for key in [b'U'].into_iter().chain(code_point.bytes()) {
                keyboard.press(key.into(), false);
                keyboard.press(key.into(), true);
            }
            keyboard.press(LEFT_SHIFT, true);
            keyboard.press(LEFT_CONTROL, true);
        }
    }

    pub fn create_gamepad(&mut self, context: *mut c_void, id: usize, arrival: &Arrival) -> bool {
        let settings = settings::get().input;
        let has = |capability| arrival.capabilities & capability != 0;
        let has_motion = has(capabilities::ACCELEROMETER | capabilities::GYROSCOPE);
        let has_touchpad = has(capabilities::TOUCHPAD);
        let (profile, reason) = match (settings.gamepad.to_str().as_str(), arrival.kind) {
            ("xone", _) => (Profile::XboxOne, "manual selection"),
            ("ds4", _) => (Profile::DualShock4, "manual selection"),
            ("ds5", _) => (Profile::DualSense, "manual selection"),
            ("switch", _) => (Profile::SwitchPro, "manual selection"),
            (
                _,
                kind @ (gamepad::TYPE_XBOX | gamepad::TYPE_PLAYSTATION | gamepad::TYPE_NINTENDO),
            ) => (
                match kind {
                    gamepad::TYPE_XBOX => Profile::XboxOne,
                    gamepad::TYPE_PLAYSTATION => Profile::DualSense,
                    _ => Profile::SwitchPro,
                },
                "auto-selected by client-reported type",
            ),
            _ if settings.motion_as_ds4 && has_motion => (
                Profile::DualSense,
                "auto-selected by motion sensor presence",
            ),
            _ if settings.touchpad_as_ds4 && has_touchpad => {
                (Profile::DualSense, "auto-selected by touchpad presence")
            }
            _ => (Profile::XboxOne, "default"),
        };
        let name = match profile {
            Profile::XboxOne => "Xbox One controller",
            Profile::SwitchPro => "Nintendo Pro controller",
            Profile::DualShock4 => "DualShock 4 controller",
            Profile::DualSense => "DualSense controller",
        };
        info!("Gamepad {id} will be {name} ({reason})");

        let is_playstation = matches!(profile, Profile::DualShock4 | Profile::DualSense);
        if is_playstation {
            for (missing, what) in [
                (!has_motion, "motion sensors active"),
                (!has_touchpad, "a touchpad"),
            ] {
                if missing {
                    warn!(
                        "Gamepad {id} is emulating a PlayStation controller, but the client gamepad doesn't have {what}"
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
                        "Gamepad {id} has {what} not usable when emulating a joypad different from DS5"
                    );
                }
            }
        }

        let queue = Queue::open(context);
        let created = if is_playstation {
            Playstation::create(profile == Profile::DualSense, id as u8, arrival, queue)
                .map(Gamepad::Playstation)
        } else {
            Joypad::create(profile == Profile::SwitchPro, arrival.controller, queue)
                .map(Gamepad::Joypad)
        };
        self.gamepads[id] = accept(created, name);
        self.gamepads[id].is_some()
    }

    pub fn remove_gamepad(&mut self, id: usize) {
        self.gamepads[id] = None;
    }

    pub fn update_gamepad(&mut self, id: usize, state: &GamepadState) {
        match &self.gamepads[id] {
            Some(Gamepad::Joypad(joypad)) => joypad.update(state),
            Some(Gamepad::Playstation(playstation)) => {
                let mut state = *state;
                if !playstation.is_dualsense
                    && state.buttons & buttons::BACK != 0
                    && settings::get().input.ds4_back_as_touchpad_click
                {
                    state.buttons |= buttons::TOUCHPAD;
                }
                playstation.update(state);
            }
            None => {}
        }
    }

    pub fn touch_gamepad(&mut self, id: usize, touch: &Touch) {
        if let Some(Gamepad::Playstation(playstation)) = &self.gamepads[id] {
            playstation.touch(touch);
        }
    }

    pub fn move_gamepad(&mut self, id: usize, kind: MotionKind, motion: [f32; 3]) {
        if let Some(Gamepad::Playstation(playstation)) = &self.gamepads[id] {
            playstation.set_motion(kind, motion);
        }
    }

    pub fn report_battery(&mut self, id: usize, state: u8, percentage: u8) {
        if let Some(Gamepad::Playstation(playstation)) = &self.gamepads[id] {
            playstation.set_battery(state, percentage);
        }
    }

    /// No virtual device presents a Steam Controller
    pub fn set_attributes(&mut self, _id: usize, _attributes: &SteamAttributes) {}

    pub fn touch(&mut self, context: usize, pen: bool, viewport: &Viewport, contact: &Contact) {
        let Some(pointers) = self.pointers.get_mut(&context) else {
            return;
        };
        if pen {
            if let Some(pen) = &mut pointers.pen {
                pen.place(contact);
            }
        } else if let Some(touchscreen) = &pointers.touchscreen {
            let output = String::from_utf8_lossy(unsafe { viewport.output_name.as_bytes() });
            touchscreen.submit(&output, contact);
        }
    }

    /// Not advertised to clients
    pub fn trackpad(&mut self, _context: usize, _trackpad: &Trackpad) {}
}

/// Whether some driver can provide a virtual controller, with what is missing in the log
#[unsafe(no_mangle)]
extern "C" fn rust_input_probe_gamepads() -> bool {
    let open = |path| File::options().read(true).write(true).open(path);
    let mut any = false;
    for (names, access) in [
        (["ds4"].as_slice(), open("/dev/uhid")),
        (
            &["ds5"],
            open(playstation::GADGET_PATH).or_else(|_| open("/dev/uhid")),
        ),
        (&["xone", "switch"], open("/dev/uinput")),
    ] {
        match access {
            Ok(_) => any = true,
            Err(e) => {
                for name in names {
                    warn!("Gamepad {name} is disabled due to {e}");
                }
            }
        }
    }
    any
}

/// The input that the client may send, as platform_caps
#[unsafe(no_mangle)]
extern "C" fn rust_input_get_capabilities() -> u32 {
    const PEN_TOUCH: u32 = 0x01;
    const CONTROLLER_TOUCH: u32 = 0x02;
    let gamepad = settings::get().input.gamepad;
    // Both Sony virtual controllers expose a touchpad. Auto can select either.
    if matches!(gamepad.to_bytes(), b"ds4" | b"ds5" | b"auto") {
        PEN_TOUCH | CONTROLLER_TOUCH
    } else {
        PEN_TOUCH
    }
}
