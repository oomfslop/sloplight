//! The network interface that carries the traffic to a client

#[cfg(target_os = "linux")]
use std::net::{SocketAddr, UdpSocket};
use std::net::IpAddr;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::{fs, io};

#[cfg(target_os = "linux")]
use if_addrs::{IfOperStatus, Interface};

#[derive(Default)]
pub struct Route {
    /// Zero unless the interface is an active full-duplex wired link: tunnel and Wi-Fi link rates
    /// are not usable estimates of packet throughput
    pub bps: u64,
    /// LUID on Windows, index on Linux
    pub interface: u64,
    pub description: String,
}

#[cfg(windows)]
pub fn find(source: IpAddr, target: IpAddr) -> Option<Route> {
    use std::net::SocketAddr;

    use windows::Win32::NetworkManagement::IpHelper::{
        GetBestRoute2, GetIfEntry2, IF_TYPE_ETHERNET_CSMACD, MIB_IF_ROW2, MIB_IPFORWARD_ROW2,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::SOCKADDR_INET;

    use crate::vdriver::to_string;

    let (source, target) = (source.to_canonical(), target.to_canonical());
    if source.is_ipv4() != target.is_ipv4() {
        return None;
    }
    let to_inet = |ip| SOCKADDR_INET::from(SocketAddr::new(ip, 0));
    let local = to_inet(source);
    let mut route = MIB_IPFORWARD_ROW2::default();
    let mut selected = SOCKADDR_INET::default();
    unsafe {
        GetBestRoute2(
            None,
            0,
            (!source.is_unspecified()).then_some(&raw const local),
            &to_inet(target),
            0,
            &mut route,
            &mut selected,
        )
    }
    .ok()
    .ok()?;
    let interface = unsafe { route.InterfaceLuid.Value };
    let mut row = MIB_IF_ROW2 {
        InterfaceLuid: route.InterfaceLuid,
        ..Default::default()
    };
    if unsafe { GetIfEntry2(&mut row) }.is_err() {
        return Some(Route {
            interface,
            ..Default::default()
        });
    }
    let speed = row.TransmitLinkSpeed;
    let is_wired = row.OperStatus == IfOperStatusUp
        && speed != u64::MAX
        && row.Type == IF_TYPE_ETHERNET_CSMACD;
    let alias = to_string(&row.Alias);
    Some(Route {
        bps: if is_wired { speed } else { 0 },
        interface,
        description: if alias.is_empty() {
            alias
        } else {
            format!(
                "{alias} (ifType {}, transmit {} Mbps)",
                row.Type,
                speed / 1_000_000
            )
        },
    })
}

/// Zero if the interface isn't an active full-duplex wired link
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
pub fn find(source: IpAddr, target: IpAddr) -> Option<Route> {
    let (source, target) = (source.to_canonical(), target.to_canonical());
    let found = find_interface((source, 0).into(), (target, 9).into()).ok()?;
    let bps = get_ethernet_speed_bps(&found.name);
    Some(Route {
        bps,
        interface: found.index.unwrap_or(0).into(),
        description: format!("{} (transmit {} Mbps)", found.name, bps / 1_000_000),
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn find(_: IpAddr, _: IpAddr) -> Option<Route> {
    None
}
