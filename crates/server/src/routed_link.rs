//! The outbound Ethernet speed for the route to a client

use std::fs;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::path::Path;

use if_addrs::{IfOperStatus, Interface};

use crate::WriteBytes;

/// Zero if the interface isn't an active full-duplex wired link
fn get_ethernet_speed_bps(name: &str) -> u64 {
    let path = Path::new("/sys/class/net").join(name);
    // Virtual devices commonly advertise made up rates
    if !path.join("device").exists()
        || path.join("wireless").exists()
        || path.join("phy80211").exists()
    {
        return 0;
    }
    let read = |file: &str| fs::read_to_string(path.join(file)).unwrap_or_default();
    // ARPHRD_ETHER
    if read("type").trim() != "1" || read("duplex").trim() != "full" {
        return 0;
    }
    let mbps = read("speed").trim().parse().unwrap_or(0);
    if (1..=400_000).contains(&mbps) {
        mbps * 1_000_000
    } else {
        0
    }
}

/// Finds the interface that routes from the source to the target, without sending anything
fn find_interface(source: SocketAddr, target: SocketAddr) -> io::Result<Interface> {
    let socket = UdpSocket::bind(source)?;
    socket.connect(target)?;
    let local = socket.local_addr()?;
    let scope = match local {
        SocketAddr::V4(_) => 0,
        SocketAddr::V6(local) => local.scope_id(),
    };
    if_addrs::get_if_addrs()?
        .into_iter()
        .find(|interface| {
            interface.ip() == local.ip()
                && (scope == 0 || interface.index == Some(scope))
                && interface.oper_status == IfOperStatus::Up
                && !interface.is_loopback()
        })
        .ok_or(io::ErrorKind::NotFound.into())
}

/// An address, IPv4 ones mapped to IPv6
#[repr(C)]
pub struct RawAddress {
    bytes: [u8; 16],
    scope: u32,
}

impl RawAddress {
    fn with_port(&self, port: u16) -> SocketAddr {
        let address = Ipv6Addr::from(self.bytes);
        match address.to_canonical() {
            IpAddr::V6(_) => SocketAddrV6::new(address, port, 0, self.scope).into(),
            address => (address, port).into(),
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_get_routed_link(
    source: RawAddress,
    target: RawAddress,
    interface: *mut u32,
    context: *mut std::ffi::c_void,
    write_name: WriteBytes,
) -> u64 {
    let Ok(found) = find_interface(source.with_port(0), target.with_port(9)) else {
        return 0;
    };
    unsafe {
        *interface = found.index.unwrap_or(0);
        write_name(context, found.name.as_ptr(), found.name.len());
    }
    get_ethernet_speed_bps(&found.name)
}
