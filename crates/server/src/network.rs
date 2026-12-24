//! Address classes, and the ports and addresses the servers use

use std::net::{IpAddr, Ipv6Addr};

use log::warn;

use crate::settings;

pub const HTTP_PORT: i32 = 0;
pub const HTTPS_PORT: i32 = -5;
pub const WEB_UI_PORT: i32 = 1;
pub const VIDEO_PORT: i32 = 9;
pub const CONTROL_PORT: i32 = 10;
pub const AUDIO_PORT: i32 = 11;
pub const RTSP_PORT: i32 = 21;

#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub enum Scope {
    Pc,
    Lan,
    Wan,
}

impl Scope {
    pub fn parse(name: &str) -> Self {
        match name {
            "wan" => Scope::Wan,
            "lan" => Scope::Lan,
            _ => Scope::Pc,
        }
    }

    /// The scope of an address, possibly an IPv4 one mapped to IPv6; WAN if it's malformed
    pub fn of(address: &str) -> Self {
        let address = address
            .split_once('%')
            .map_or(address, |(address, _)| address);
        match address.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
            Ok(IpAddr::V4(ip)) => {
                // A range's network and broadcast addresses aren't its hosts
                let is_host = |network: [u8; 4], prefix: u32| {
                    let first = u32::from_be_bytes(network);
                    let last = first | (u32::MAX >> prefix);
                    (first + 1..last).contains(&ip.to_bits())
                };
                if is_host([127, 0, 0, 0], 8) {
                    Scope::Pc
                } else if is_host([192, 168, 0, 0], 16)
                    || is_host([172, 16, 0, 0], 12)
                    || is_host([10, 0, 0, 0], 8)
                    || is_host([100, 64, 0, 0], 10)
                    || is_host([169, 254, 0, 0], 16)
                {
                    Scope::Lan
                } else {
                    Scope::Wan
                }
            }
            Ok(IpAddr::V6(Ipv6Addr::LOCALHOST)) => Scope::Pc,
            Ok(IpAddr::V6(ip))
                if ip.is_unique_local() || ip.segments()[..4] == [0xfe80, 0, 0, 0] =>
            {
                Scope::Lan
            }
            _ => Scope::Wan,
        }
    }
}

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

/// Never 0, optional 1, mandatory 2
pub fn get_encryption_mode(address: &str) -> i32 {
    let stream = settings::get().stream;
    if Scope::of(address) == Scope::Wan {
        stream.wan_encryption_mode
    } else {
        stream.lan_encryption_mode
    }
}
