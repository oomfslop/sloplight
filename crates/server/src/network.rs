//! The ports and addresses the servers use

use std::net::IpAddr;

use log::warn;

use crate::settings;

pub const WEB_UI_PORT: i32 = 1;

/// The port at an offset from the configured one
pub fn map_port(offset: i32) -> u16 {
    let port = (i32::from(settings::get().sunshine.port) + offset) as u16;
    if port < 1024 {
        warn!("Port out of range: {port}");
    }
    port
}

pub fn is_ipv4_only() -> bool {
    settings::get().sunshine.address_family.to_str() == "ipv4"
}

/// The configured address to listen on, else any
pub fn get_bind_address() -> String {
    match settings::get().sunshine.bind_address.to_str().trim() {
        "" if is_ipv4_only() => "0.0.0.0".into(),
        "" => "::".into(),
        address => address.into(),
    }
}

/// An address as the host of a URL
pub fn format_url_host(address: &str) -> String {
    let (ip, zone) = match address.split_once('%') {
        Some((ip, zone)) => (ip, format!("%25{zone}")),
        None => (address, String::new()),
    };
    match ip.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
        Ok(IpAddr::V6(ip)) => format!("[{ip}{zone}]"),
        Ok(ip) => ip.to_string(),
        Err(_) => address.into(),
    }
}

/// Where a browser on this machine opens the web UI
pub fn get_web_ui_url(path: &str) -> String {
    let address = get_bind_address();
    let host = match address
        .split('%')
        .next()
        .and_then(|ip| ip.parse::<IpAddr>().ok())
    {
        Some(ip) if ip.is_unspecified() && ip.is_ipv4() => "127.0.0.1".into(),
        Some(ip) if ip.is_unspecified() => "localhost".into(),
        _ => format_url_host(&address),
    };
    format!("https://{host}:{}{path}", map_port(WEB_UI_PORT))
}
