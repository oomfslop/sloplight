//! Hands input to the platform's injector

use std::sync::Mutex;

#[cfg(target_os = "linux")]
use super::linux::Injector;
#[cfg(target_os = "macos")]
use super::macos::Injector;
#[cfg(windows)]
use super::windows::Injector;

/// Used on the input thread
static INJECTOR: Mutex<Option<Injector>> = Mutex::new(None);

/// None if input isn't running
pub fn with_injector<R>(run: impl FnOnce(&mut Injector) -> R) -> Option<R> {
    INJECTOR.lock().unwrap().as_mut().map(run)
}

pub fn start() {
    *INJECTOR.lock().unwrap() = Some(Injector::new());
}

pub fn stop() {
    let injector = INJECTOR.lock().unwrap().take();
    drop(injector);
}
