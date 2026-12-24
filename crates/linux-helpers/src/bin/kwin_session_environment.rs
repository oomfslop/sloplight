#![cfg_attr(target_os = "linux", no_main)]

#[cfg(target_os = "linux")]
linux_helpers::define_main!(linux_helpers::kwin_session_environment::run);

#[cfg(not(target_os = "linux"))]
fn main() {}
