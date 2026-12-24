//! For the packaged programs that run in the desktop session, which are in C++

use std::borrow::Cow;
use std::ffi::{CStr, c_char, c_int, c_void};

use crate::{lutris, provider_scan, providers, steam};

pub type WriteBytes = unsafe extern "C" fn(context: *mut c_void, data: *const u8, length: usize);

pub fn to_str<'a>(text: *const c_char) -> Cow<'a, str> {
    unsafe { CStr::from_ptr(text) }.to_string_lossy()
}

fn write_text(context: *mut c_void, write: WriteBytes, text: &str) {
    unsafe { write(context, text.as_ptr(), text.len()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_steam_discover(context: *mut c_void, write: WriteBytes) {
    let roots: Vec<String> = steam::get_default_library_roots()
        .iter()
        .map(|root| providers::generic(root))
        .collect();
    let games = steam::describe_games(&steam::discover(&[]));
    write_text(
        context,
        write,
        &serde_json::json!({"roots": roots, "games": games}).to_string(),
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_steam_session_launch_command(
    app_id: u32,
    policy: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) {
    let command = serde_json::from_str(&to_str(policy))
        .map(|policy| steam::get_session_launch_command(app_id, &policy))
        .unwrap_or_default();
    write_text(context, write, &command);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_provider_get_directory(
    provider: *const c_char,
    id: u64,
    context: *mut c_void,
    write: WriteBytes,
) {
    write_text(
        context,
        write,
        &providers::generic(&lutris::get_directory(&to_str(provider), id)),
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_provider_scan(argc: c_int, argv: *const *const c_char) -> c_int {
    let args: Vec<String> = (0..argc as usize)
        .map(|i| to_str(unsafe { *argv.add(i) }).into_owned())
        .collect();
    provider_scan::run_scanner(&args)
}
