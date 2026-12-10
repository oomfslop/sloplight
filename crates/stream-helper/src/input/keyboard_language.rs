//! The host keyboard layout follows the input source picked on this Mac, so
//! the host can type in it too.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gamestream::http::NvHttp;

pub struct KeyboardLanguageSync {
    http: Option<NvHttp>,
    sent: String,
    /// Not a Sloplight server, or one too old: don't ask again
    unsupported: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    observer: Option<objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>>,
}

impl KeyboardLanguageSync {
    pub fn new(http: Option<NvHttp>) -> KeyboardLanguageSync {
        KeyboardLanguageSync {
            http,
            sent: String::new(),
            unsupported: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "macos")]
            observer: None,
        }
    }

    pub fn sync(&mut self, force: bool) {
        let language = get_current();
        if language.is_empty() || self.unsupported.load(Ordering::Acquire) || (!force && language == self.sent) {
            return;
        }
        let Some(http) = self.http.clone() else {
            return;
        };
        self.sent = language.clone();
        let unsupported = self.unsupported.clone();
        std::thread::spawn(move || {
            if http.set_keyboard_language(&language).is_err() {
                info!("The host doesn't take the keyboard language ({language})");
                unsupported.store(true, Ordering::Release);
            }
        });
    }

    /// Syncs again whenever the user picks another input source
    #[cfg(target_os = "macos")]
    pub fn watch(&mut self) {
        use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSOperationQueue, NSString};

        self.stop_watching();
        let name = unsafe { &*mac::kTISNotifySelectedKeyboardInputSourceChanged.cast::<NSString>() };
        let block = block2::RcBlock::new(|_: std::ptr::NonNull<NSNotification>| {
            super::push_input_event(super::InputEvent::KeyboardLanguageChanged);
        });
        let center = NSDistributedNotificationCenter::defaultCenter();
        self.observer =
            Some(unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, Some(&NSOperationQueue::mainQueue()), &block) });
    }

    #[cfg(target_os = "macos")]
    pub fn stop_watching(&mut self) {
        if let Some(observer) = self.observer.take() {
            unsafe { objc2_foundation::NSDistributedNotificationCenter::defaultCenter().removeObserver(AsRef::<objc2::runtime::AnyObject>::as_ref(&*observer)) };
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn watch(&mut self) {}

    #[cfg(not(target_os = "macos"))]
    pub fn stop_watching(&mut self) {}
}

/// "en", "ru", "zh-Hans", ... (empty when unknown)
#[cfg(target_os = "macos")]
fn get_current() -> String {
    use objc2_foundation::{NSArray, NSString};

    let source = unsafe { mac::TISCopyCurrentKeyboardInputSource() };
    if source.is_null() {
        return String::new();
    }
    let languages = unsafe { mac::TISGetInputSourceProperty(source, mac::kTISPropertyInputSourceLanguages) };
    let language = unsafe { languages.cast::<NSArray<NSString>>().as_ref() }.and_then(|l| l.firstObject()).map(|l| l.to_string());
    unsafe { mac::CFRelease(source) };
    language.unwrap_or_default()
}

#[cfg(not(target_os = "macos"))]
fn get_current() -> String {
    String::new()
}

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals)]
mod mac {
    use std::ffi::c_void;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        pub static kTISPropertyInputSourceLanguages: *const c_void;
        pub static kTISNotifySelectedKeyboardInputSourceChanged: *const c_void;
        pub fn TISCopyCurrentKeyboardInputSource() -> *mut c_void;
        pub fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *mut c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFRelease(cf: *const c_void);
    }
}
