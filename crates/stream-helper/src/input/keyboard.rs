use std::ffi::{CStr, c_char};

use moonlight_common::*;
use sdl3_sys::everything::*;

use super::{CSK_ALWAYS, CSK_OFF, Input};
use crate::session::request_quit;

const VK_LCONTROL: i16 = (0xA2 | 0x8000) as i16;

#[derive(Clone, Copy)]
pub enum KeyCombo {
    Quit,
    UngrabInput,
    ToggleFullScreen,
    ToggleStatsOverlay,
    ToggleMouseMode,
    ToggleCursorHide,
    ToggleMinimize,
    PasteText,
    TogglePointerRegionLock,
    QuitAndExit,
    ToggleKeyboardGrab,
    ToggleQuickMenu,
}

/// (combo, key code, scancode, enabled)
pub fn get_special_key_combos(desktop: bool) -> [(KeyCombo, SDL_Keycode, SDL_Scancode, bool); 12] {
    [
        (KeyCombo::Quit, SDLK_Q, SDL_SCANCODE_Q, true),
        (KeyCombo::UngrabInput, SDLK_Z, SDL_SCANCODE_Z, desktop),
        (KeyCombo::ToggleFullScreen, SDLK_X, SDL_SCANCODE_X, desktop),
        (KeyCombo::ToggleStatsOverlay, SDLK_S, SDL_SCANCODE_S, true),
        (KeyCombo::ToggleMouseMode, SDLK_M, SDL_SCANCODE_M, true),
        (KeyCombo::ToggleCursorHide, SDLK_C, SDL_SCANCODE_C, true),
        (KeyCombo::ToggleMinimize, SDLK_D, SDL_SCANCODE_D, desktop),
        (KeyCombo::PasteText, SDLK_V, SDL_SCANCODE_V, true),
        (KeyCombo::TogglePointerRegionLock, SDLK_L, SDL_SCANCODE_L, true),
        (KeyCombo::QuitAndExit, SDLK_E, SDL_SCANCODE_E, true),
        (KeyCombo::ToggleKeyboardGrab, SDLK_K, SDL_SCANCODE_K, desktop),
        (KeyCombo::ToggleQuickMenu, SDLK_BACKSLASH, SDL_SCANCODE_BACKSLASH, true),
    ]
}

impl Input {
    fn perform_special_key_combo(&mut self, combo: KeyCombo) {
        match combo {
            KeyCombo::Quit => {
                info!("Detected quit key combo");
                request_quit();
            }
            KeyCombo::UngrabInput => {
                info!("Detected mouse capture toggle combo");
                // Stop handling future input
                self.set_capture_active(!self.is_capture_active());
                // Force raise all keys to ensure they aren't stuck,
                // since we won't get their key up events.
                self.raise_all_keys();
            }
            KeyCombo::ToggleFullScreen => {
                info!("Detected full-screen toggle combo");
                crate::session::push_user_event(crate::session::UserEvent::ToggleFullscreen, std::ptr::null_mut());
                // Force raise all keys just be safe across this full-screen/windowed
                // transition just in case key events get lost.
                self.raise_all_keys();
            }
            KeyCombo::ToggleStatsOverlay => {
                info!("Detected stats toggle combo");
                crate::overlay::toggle_performance_overlay();
            }
            KeyCombo::ToggleMouseMode => {
                info!("Detected mouse mode toggle combo");
                // Uncapture input
                self.set_capture_active(false);
                // Toggle mouse mode
                self.absolute_mouse_mode = !self.absolute_mouse_mode;
                // Recapture input
                self.set_capture_active(true);
            }
            KeyCombo::ToggleCursorHide => {
                info!("Detected show mouse combo");
                if !unsafe { SDL_GetWindowRelativeMouseMode(self.window) } {
                    self.cursor_visible_while_captured = !self.cursor_visible_while_captured;
                    self.show_cursor(self.cursor_visible_while_captured);
                } else {
                    warn!("Cursor can only be shown in remote desktop mouse mode");
                }
            }
            KeyCombo::ToggleMinimize => {
                info!("Detected minimize combo");
                unsafe { SDL_MinimizeWindow(self.window) };
            }
            KeyCombo::PasteText => {
                info!("Detected type clipboard text combo");
                // Force raise all keys to ensure that none of them interfere
                // with the text we're going to type.
                self.raise_all_keys();
                let text = if unsafe { SDL_HasClipboardText() } { unsafe { SDL_GetClipboardText() } } else { std::ptr::null_mut() };
                if text.is_null() {
                    warn!("No text in clipboard to paste!");
                    return;
                }
                // Sending both CR and LF will lead to two newlines in the destination for
                // each newline in the source, so we fix up any CRLFs into just a single LF.
                let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
                let fixed: Vec<u8> =
                    bytes.iter().enumerate().filter(|&(i, &b)| b != b'\r' || bytes.get(i + 1) != Some(&b'\n')).map(|(_, &b)| b).collect();
                unsafe { SDL_free(text.cast()) };
                unsafe { LiSendUtf8TextEvent(fixed.as_ptr().cast(), fixed.len() as u32) };
            }
            KeyCombo::TogglePointerRegionLock => {
                info!("Detected pointer region lock toggle combo");
                self.pointer_region_lock_active = !self.pointer_region_lock_active;
                // Remember that the user changed this manually, so we don't mess with it anymore
                // during windowed <-> full-screen transitions.
                self.pointer_region_lock_toggled_by_user = true;
                // Apply the new region lock
                self.update_pointer_region_lock();
            }
            KeyCombo::QuitAndExit => {
                info!("Detected quitAndExit key combo");
                crate::session::QUIT_APP_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
                request_quit();
            }
            KeyCombo::ToggleQuickMenu => {
                info!("Detected quick menu toggle combo");
                // ponytail: no quick menu yet
            }
            KeyCombo::ToggleKeyboardGrab => {
                info!("Detected keyboard grab toggle combo");
                // Toggle the system key capture mode
                self.capture_sys_keys_mode = if self.is_system_key_capture_active() { CSK_OFF } else { CSK_ALWAYS };
                self.update_keyboard_grab_state();
            }
        }
    }

    pub(super) fn handle_key_event(&mut self, event: &SDL_KeyboardEvent) {
        // A host that takes our repeats gets them, at this Mac's key repeat delay
        // and rate (and marked as repeats); others repeat held keys themselves
        let client_repeats = LiGetHostFeatureFlags() & LI_FF_CLIENT_KEY_REPEAT != 0;
        if event.repeat && !client_repeats {
            // Ignore repeat key down events
            return;
        }
        let repeat_flags = match (client_repeats && event.down, event.repeat) {
            (false, _) => 0,
            (true, true) => SS_KBE_FLAG_REPEAT,
            (true, false) => SS_KBE_FLAG_CLIENT_REPEATS,
        };
        let gui = event.r#mod & SDL_KMOD_GUI != 0;

        if self.swallow_command_key && (event.scancode == SDL_SCANCODE_LGUI || event.scancode == SDL_SCANCODE_RGUI) {
            // App-window mode: Cmd is the Mac's, never the host's Windows key;
            // its shortcuts are translated below
            if !event.down && self.cmd_ctrl_down && !gui {
                LiSendKeyboardEvent2(VK_LCONTROL, KEY_ACTION_UP, 0, 0);
                self.cmd_ctrl_down = false;
            }
            return;
        }

        // Check for our special key combos
        if event.down
            && !event.repeat
            && event.r#mod & SDL_KMOD_CTRL != 0
            && event.r#mod & SDL_KMOD_ALT != 0
            && event.r#mod & SDL_KMOD_SHIFT != 0
        {
            // First we test the SDLK combos for matches,
            // that way we ensure that latin keyboard users
            // can match to the key they see on their keyboards.
            // If nothing matches that, we'll then go on to
            // checking scancodes so non-latin keyboard users
            // can have working hotkeys (though possibly in
            // odd positions). We must do all SDLK tests before
            // any scancode tests to avoid issues in cases
            // where the SDLK for one shortcut collides with
            // the scancode of another.
            let combos = self.special_key_combos;
            let combo = combos
                .iter()
                .find(|c| c.3 && c.1 == event.key)
                .or_else(|| combos.iter().find(|c| c.3 && c.2 == event.scancode));
            if let Some(&(combo, ..)) = combo {
                self.perform_special_key_combo(combo);
                return;
            }
        }

        let mut modifiers = 0;
        if event.r#mod & SDL_KMOD_CTRL != 0 {
            modifiers |= MODIFIER_CTRL;
        }
        if event.r#mod & SDL_KMOD_ALT != 0 {
            modifiers |= MODIFIER_ALT;
        }
        if event.r#mod & SDL_KMOD_SHIFT != 0 {
            modifiers |= MODIFIER_SHIFT;
        }
        if gui && self.is_system_key_capture_active() {
            modifiers |= MODIFIER_META;
        }

        let Some((key_code, extended, non_normalized)) = get_virtual_key(event.scancode) else {
            info!("Unhandled button event: {}", event.scancode.0);
            return;
        };
        if (event.scancode == SDL_SCANCODE_LGUI || event.scancode == SDL_SCANCODE_RGUI) && !self.is_system_key_capture_active() {
            return;
        }
        if extended {
            modifiers |= MODIFIER_EXTENDED;
        }
        let key_code = (key_code | 0x8000) as i16;
        let flags = if non_normalized { SS_KBE_FLAG_NON_NORMALIZED } else { 0 };

        if self.swallow_command_key && self.translate_command_shortcut(event, key_code, modifiers, repeat_flags) {
            return;
        }

        // Track the key state so we always know which keys are down
        let state = (key_code, modifiers & MODIFIER_EXTENDED, flags);
        if event.down {
            self.keys_down.insert(state);
        } else {
            self.keys_down.remove(&state);
        }
        LiSendKeyboardEvent2(key_code, if event.down { KEY_ACTION_DOWN } else { KEY_ACTION_UP }, modifiers, flags | repeat_flags);
    }

    /// App-window mode: is the key the Cmd shortcut's (or its release or repeat),
    /// sent translated or not at all?
    fn translate_command_shortcut(&mut self, event: &SDL_KeyboardEvent, key_code: i16, modifiers: c_char, repeat_flags: c_char) -> bool {
        // A key sent translated is released as it was sent, whatever was let go first
        let sc = event.scancode;
        if !event.down
            && let Some((vk, mods)) = self.cmd_translated.remove(&sc)
        {
            LiSendKeyboardEvent2(vk, KEY_ACTION_UP, mods, 0);
            return true;
        }
        if event.repeat
            && let Some(&(vk, mods)) = self.cmd_translated.get(&sc)
        {
            // Repeated as it was sent
            LiSendKeyboardEvent2(vk, KEY_ACTION_DOWN, mods, repeat_flags);
            return true;
        }
        if event.r#mod & SDL_KMOD_GUI == 0 {
            return false;
        }
        if !event.down {
            return true;
        }
        // The Mac's own shortcuts stay the Mac's
        if [SDL_SCANCODE_Q, SDL_SCANCODE_H, SDL_SCANCODE_M, SDL_SCANCODE_TAB, SDL_SCANCODE_GRAVE, SDL_SCANCODE_SPACE].contains(&sc) {
            return true;
        }
        // Cmd shortcuts are the host's Ctrl ones; Cmd+arrows move to the
        // line's or document's ends, Cmd+[ and ] go back and forward
        let (home, end) = ((0x24 | 0x8000) as i16, (0x23 | 0x8000) as i16);
        let mut mods = modifiers & (MODIFIER_SHIFT | MODIFIER_ALT);
        let (vk, ctrl) = match sc {
            SDL_SCANCODE_LEFT => (home, false),
            SDL_SCANCODE_RIGHT => (end, false),
            SDL_SCANCODE_UP => (home, true),
            SDL_SCANCODE_DOWN => (end, true),
            SDL_SCANCODE_LEFTBRACKET => ((0xA6 | 0x8000) as i16, false), // Browser back
            SDL_SCANCODE_RIGHTBRACKET => ((0xA7 | 0x8000) as i16, false), // Browser forward
            _ => (key_code, true),
        };
        if [SDL_SCANCODE_LEFT, SDL_SCANCODE_RIGHT, SDL_SCANCODE_UP, SDL_SCANCODE_DOWN].contains(&sc) {
            mods |= MODIFIER_EXTENDED;
        }
        if ctrl {
            if !self.cmd_ctrl_down {
                LiSendKeyboardEvent2(VK_LCONTROL, KEY_ACTION_DOWN, MODIFIER_CTRL, 0);
                self.cmd_ctrl_down = true;
            }
            mods |= MODIFIER_CTRL;
        }
        // (a repeat of a key pressed before Cmd was)
        if event.repeat {
            return true;
        }
        self.cmd_translated.insert(sc, (vk, mods));
        LiSendKeyboardEvent2(vk, KEY_ACTION_DOWN, mods, repeat_flags);
        true
    }

    pub fn raise_all_keys(&mut self) {
        if self.keys_down.is_empty() {
            return;
        }
        info!("Raising {} keys", self.keys_down.len());
        for (key_code, modifiers, flags) in self.keys_down.drain() {
            LiSendKeyboardEvent2(key_code, KEY_ACTION_UP, modifiers, flags);
        }
    }
}

/// The Windows virtual key of a scancode: (VK, extended, not to be converted to a scancode on the host).
/// Scancodes rather than key codes because GFE corrects for AZERTY layouts on
/// the host and depends on receiving VK values matching a QWERTY layout.
fn get_virtual_key(scancode: SDL_Scancode) -> Option<(u16, bool, bool)> {
    let s = scancode.0;
    let range = |first: SDL_Scancode, last: SDL_Scancode, vk: u16| (first.0..=last.0).contains(&s).then(|| vk + (s - first.0) as u16);
    // SDL puts 0 after 9 (on the keypad too), Windows before 1
    if let Some(vk) = range(SDL_SCANCODE_1, SDL_SCANCODE_9, 0x31)
        .or_else(|| range(SDL_SCANCODE_A, SDL_SCANCODE_Z, 0x41))
        .or_else(|| range(SDL_SCANCODE_F1, SDL_SCANCODE_F12, 0x70))
        .or_else(|| range(SDL_SCANCODE_F13, SDL_SCANCODE_F24, 0x7C))
        .or_else(|| range(SDL_SCANCODE_KP_1, SDL_SCANCODE_KP_9, 0x61))
    {
        return Some((vk, false, false));
    }
    Some(match scancode {
        SDL_SCANCODE_BACKSPACE => (0x08, false, false),
        SDL_SCANCODE_TAB => (0x09, false, false),
        SDL_SCANCODE_CLEAR => (0x0C, false, false),
        SDL_SCANCODE_KP_ENTER => (0x0D, true, false),
        SDL_SCANCODE_RETURN => (0x0D, false, false),
        SDL_SCANCODE_PAUSE => (0x13, false, false),
        SDL_SCANCODE_CAPSLOCK => (0x14, false, false),
        SDL_SCANCODE_ESCAPE => (0x1B, false, false),
        SDL_SCANCODE_SPACE => (0x20, false, false),
        SDL_SCANCODE_PAGEUP => (0x21, true, false),
        SDL_SCANCODE_PAGEDOWN => (0x22, true, false),
        SDL_SCANCODE_END => (0x23, true, false),
        SDL_SCANCODE_HOME => (0x24, true, false),
        SDL_SCANCODE_LEFT => (0x25, true, false),
        SDL_SCANCODE_UP => (0x26, true, false),
        SDL_SCANCODE_RIGHT => (0x27, true, false),
        SDL_SCANCODE_DOWN => (0x28, true, false),
        SDL_SCANCODE_SELECT => (0x29, false, false),
        SDL_SCANCODE_EXECUTE => (0x2B, false, false),
        SDL_SCANCODE_PRINTSCREEN => (0x2C, true, false),
        SDL_SCANCODE_INSERT => (0x2D, true, false),
        SDL_SCANCODE_DELETE => (0x2E, true, false),
        SDL_SCANCODE_HELP => (0x2F, false, false),
        SDL_SCANCODE_KP_0 => (0x60, false, false),
        SDL_SCANCODE_0 => (0x30, false, false),
        SDL_SCANCODE_KP_MULTIPLY => (0x6A, false, false),
        SDL_SCANCODE_KP_PLUS => (0x6B, false, false),
        SDL_SCANCODE_KP_COMMA => (0x6C, false, false),
        SDL_SCANCODE_KP_MINUS => (0x6D, false, false),
        SDL_SCANCODE_KP_PERIOD => (0x6E, false, false),
        SDL_SCANCODE_KP_DIVIDE => (0x6F, true, false),
        SDL_SCANCODE_NUMLOCKCLEAR => (0x90, false, false),
        SDL_SCANCODE_SCROLLLOCK => (0x91, false, false),
        SDL_SCANCODE_LSHIFT => (0xA0, false, false),
        SDL_SCANCODE_RSHIFT => (0xA1, false, false),
        SDL_SCANCODE_LCTRL => (0xA2, false, false),
        SDL_SCANCODE_RCTRL => (0xA3, true, false),
        SDL_SCANCODE_LALT => (0xA4, false, false),
        SDL_SCANCODE_RALT => (0xA5, true, false),
        SDL_SCANCODE_LGUI => (0x5B, true, false),
        SDL_SCANCODE_RGUI => (0x5C, true, false),
        SDL_SCANCODE_APPLICATION => (0x5D, true, false),
        SDL_SCANCODE_AC_BACK => (0xA6, true, false),
        SDL_SCANCODE_AC_FORWARD => (0xA7, true, false),
        SDL_SCANCODE_AC_REFRESH => (0xA8, true, false),
        SDL_SCANCODE_AC_STOP => (0xA9, true, false),
        SDL_SCANCODE_AC_SEARCH => (0xAA, true, false),
        SDL_SCANCODE_AC_BOOKMARKS => (0xAB, true, false),
        SDL_SCANCODE_AC_HOME => (0xAC, true, false),
        SDL_SCANCODE_SEMICOLON => (0xBA, false, false),
        SDL_SCANCODE_EQUALS => (0xBB, false, false),
        SDL_SCANCODE_COMMA => (0xBC, false, false),
        SDL_SCANCODE_MINUS => (0xBD, false, false),
        SDL_SCANCODE_PERIOD => (0xBE, false, false),
        SDL_SCANCODE_SLASH => (0xBF, false, false),
        SDL_SCANCODE_GRAVE => (0xC0, false, false),
        SDL_SCANCODE_LEFTBRACKET => (0xDB, false, false),
        SDL_SCANCODE_INTERNATIONAL3 => (0xDC, false, true),
        SDL_SCANCODE_BACKSLASH => (0xDC, false, false),
        SDL_SCANCODE_RIGHTBRACKET => (0xDD, false, false),
        SDL_SCANCODE_APOSTROPHE => (0xDE, false, false),
        SDL_SCANCODE_INTERNATIONAL1 => (0xE2, false, true),
        SDL_SCANCODE_NONUSBACKSLASH => (0xE2, false, false),
        SDL_SCANCODE_LANG1 => (0x1C, false, false),
        SDL_SCANCODE_LANG2 => (0x1D, false, false),
        _ => return None,
    })
}
