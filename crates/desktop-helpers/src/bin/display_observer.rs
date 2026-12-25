#![cfg_attr(target_os = "linux", no_main)]

#[cfg(target_os = "linux")]
linux_helpers::define_main!(desktop_helpers::display_observer::run);

#[cfg(not(target_os = "linux"))]
fn main() {}
