//! Types in the language that the client picked, with one of the signed-in user's keyboard
//! layouts for it: the window in the foreground takes it, and so does every one that comes there

use std::ptr;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use log::info;
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{LOCALE_ALLOW_NEUTRAL_NAMES, LocaleNameToLCID};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, HKEY_USERS, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, PostMessageW, WM_INPUTLANGCHANGEREQUEST,
};
use windows::core::HSTRING;

use crate::steam::user_scope::get_token_user;
use crate::win::{borrow, get_user_token};

struct Wanted {
    /// The value of its HKL
    layout: Option<usize>,
    watching: bool,
}

static WANTED: Mutex<Wanted> = Mutex::new(Wanted {
    layout: None,
    watching: false,
});

fn read_registry(root: HKEY, key: &str, value: &str) -> Option<String> {
    let mut text = [0u16; 16];
    let mut size = size_of_val(&text) as u32;
    let status = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(value),
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS).then(|| {
        String::from_utf16_lossy(&text)
            .trim_end_matches('\0')
            .to_owned()
    })
}

/// The signed-in user's layouts in their order
fn list_layouts() -> Vec<u32> {
    let parse = |text: &str| u32::from_str_radix(text, 16).unwrap_or(0);
    let Some((sid, _)) = get_user_token(false).and_then(|token| get_token_user(borrow(&token)))
    else {
        return Vec::new();
    };
    let read_user = |key: &str, value: &str| {
        read_registry(HKEY_USERS, &format!("{sid}\\Keyboard Layout\\{key}"), value)
    };
    (1..64)
        .map_while(|i| read_user("Preload", &i.to_string()))
        .map(|preload| {
            let layout = read_user("Substitutes", &preload).unwrap_or_else(|| preload.clone());
            // The low word is the language, the high word which of its layouts
            let id = parse(&layout);
            let variant = (id >> 16 != 0)
                .then(|| {
                    let key =
                        format!("SYSTEM\\CurrentControlSet\\Control\\Keyboard Layouts\\{layout}");
                    read_registry(HKEY_LOCAL_MACHINE, &key, "Layout Id")
                })
                .flatten()
                .map(|variant| 0xF000 | parse(&variant) & 0x0FFF);
            variant.unwrap_or(id & 0xFFFF) << 16 | parse(&preload) & 0xFFFF
        })
        .collect()
}

/// Asks the window to take the layout, as the language bar does
fn apply(window: HWND, layout: usize) {
    if window.is_invalid() {
        return;
    }
    unsafe {
        if GetKeyboardLayout(GetWindowThreadProcessId(window, None)).0 as usize != layout {
            let _ = PostMessageW(
                Some(window),
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(layout as isize),
            );
        }
    }
}

/// Windows can keep a layout per app
fn watch_foreground() {
    let mut last = ptr::null_mut();
    loop {
        thread::sleep(Duration::from_millis(250));
        let layout = {
            let mut wanted = WANTED.lock().unwrap();
            let Some(layout) = wanted.layout else {
                wanted.watching = false;
                return;
            };
            layout
        };
        let window = unsafe { GetForegroundWindow() };
        if window.0 != last {
            last = window.0;
            apply(window, layout);
        }
    }
}

pub fn set(language: &str) -> Result<(), String> {
    let locale =
        unsafe { LocaleNameToLCID(&HSTRING::from(language), LOCALE_ALLOW_NEUTRAL_NAMES) } & 0xFFFF;
    if locale == 0 {
        return Err("unknown language".to_owned());
    }
    // Else any of the language: "en" also takes English (United Kingdom)
    let layouts = list_layouts();
    let find = |mask| {
        layouts
            .iter()
            .copied()
            .find(|layout| layout & mask == locale & mask)
    };
    let Some(layout) = find(0xFFFF).or_else(|| find(0x3FF)) else {
        let error = format!("no keyboard layout for {language} on the host");
        info!("Keyboard language: {error}");
        return Err(error);
    };
    // Handles are sign-extended
    let layout = layout as i32 as isize as usize;
    let mut wanted = WANTED.lock().unwrap();
    if wanted.layout.replace(layout) != Some(layout) {
        info!("Keyboard language: {language} -> layout {layout:x}");
    }
    let was_watching = std::mem::replace(&mut wanted.watching, true);
    drop(wanted);
    apply(unsafe { GetForegroundWindow() }, layout);
    if !was_watching {
        thread::spawn(watch_foreground);
    }
    Ok(())
}

/// The host's own choice holds again
#[unsafe(no_mangle)]
extern "C" fn rust_keyboard_language_clear() {
    WANTED.lock().unwrap().layout = None;
}
