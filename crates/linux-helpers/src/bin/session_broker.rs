#![cfg_attr(target_os = "linux", no_main)]

#[cfg(target_os = "linux")]
linux_helpers::define_main!(linux_helpers::session_broker::run);

#[cfg(not(target_os = "linux"))]
fn main() {}
