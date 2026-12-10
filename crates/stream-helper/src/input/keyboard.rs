use std::collections::HashSet;
use std::ffi::c_char;

use moonlight_common::*;
use sdl3_sys::everything::*;

#[derive(Default)]
pub struct Keyboard {
    /// (key code, extended modifier, flags) of every key the host has down
    keys_down: HashSet<(i16, c_char, c_char)>,
}

impl Keyboard {
    pub fn handle_key_event(&mut self, event: &SDL_KeyboardEvent) {
        // A host that takes our repeats gets them (marked as repeats); others
        // repeat held keys themselves
        let client_repeats = LiGetHostFeatureFlags() & LI_FF_CLIENT_KEY_REPEAT != 0;
        if event.repeat && !client_repeats {
            return;
        }
        let repeat_flags = match (client_repeats && event.down, event.repeat) {
            (false, _) => 0,
            (true, true) => SS_KBE_FLAG_REPEAT,
            (true, false) => SS_KBE_FLAG_CLIENT_REPEATS,
        };

        let mut modifiers = 0;
        if event.r#mod.0 & SDL_KMOD_CTRL.0 != 0 {
            modifiers |= MODIFIER_CTRL;
        }
        if event.r#mod.0 & SDL_KMOD_ALT.0 != 0 {
            modifiers |= MODIFIER_ALT;
        }
        if event.r#mod.0 & SDL_KMOD_SHIFT.0 != 0 {
            modifiers |= MODIFIER_SHIFT;
        }

        let Some((key_code, extended, non_normalized)) = get_virtual_key(event.scancode) else {
            if event.scancode != SDL_SCANCODE_LGUI && event.scancode != SDL_SCANCODE_RGUI {
                info!("Unhandled button event: {}", event.scancode.0);
            }
            return;
        };
        if extended {
            modifiers |= MODIFIER_EXTENDED;
        }
        let key_code = (key_code | 0x8000) as i16;
        let flags = if non_normalized { SS_KBE_FLAG_NON_NORMALIZED } else { 0 };

        let state = (key_code, modifiers & MODIFIER_EXTENDED, flags);
        if event.down {
            self.keys_down.insert(state);
        } else {
            self.keys_down.remove(&state);
        }
        LiSendKeyboardEvent2(key_code, if event.down { KEY_ACTION_DOWN } else { KEY_ACTION_UP }, modifiers, flags | repeat_flags);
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
