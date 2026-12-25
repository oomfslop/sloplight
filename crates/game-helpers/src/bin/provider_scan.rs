#![cfg_attr(target_os = "linux", no_main)]

#[cfg(target_os = "linux")]
linux_helpers::define_main!(sloplight_server::desktop_helpers::scan_provider);

#[cfg(not(target_os = "linux"))]
fn main() {}
