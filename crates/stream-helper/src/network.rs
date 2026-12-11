use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::session::{UserEvent, push_user_event};

#[derive(PartialEq, Eq)]
pub enum Reachability {
    Lan,
    Vpn,
    Unknown,
}

struct NetworkPath {
    local: IpAddr,
    peer: SocketAddr,
    interface: Option<u32>,
}

struct PathState {
    path: Option<NetworkPath>,
    reconnecting: bool,
    stop_watcher: bool,
}

static PATH_STATE: Mutex<PathState> = Mutex::new(PathState { path: None, reconnecting: false, stop_watcher: false });
static PATH_WATCHER_WAKE: Condvar = Condvar::new();
pub static WATCH_NETWORK_PATH: AtomicBool = AtomicBool::new(false);

fn lock_path_state() -> MutexGuard<'static, PathState> {
    PATH_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

// The source address the OS currently routes to the host from (a UDP connect sends nothing)
pub(crate) fn get_local_address_to_host(host: &str, port: u16) -> Option<(IpAddr, SocketAddr)> {
    let peer = (host, port).to_socket_addrs().ok()?.next()?;
    let unspecified: IpAddr = if peer.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
    let socket = UdpSocket::bind((unspecified, 0)).ok()?;
    socket.connect(peer).ok()?;
    Some((socket.local_addr().ok()?.ip(), peer))
}

fn get_interface_index(address: IpAddr) -> Option<u32> {
    if_addrs::get_if_addrs().ok()?.into_iter().find(|nic| nic.is_oper_up() && nic.ip() == address)?.index
}

/// Remembers the route to the host the stream's sockets are bound to
pub fn record_network_path(host: &str, port: u16) {
    let path = get_local_address_to_host(host, port)
        .map(|(local, peer)| NetworkPath { local, peer, interface: get_interface_index(local) });
    lock_path_state().path = path;
}

// moonlight-common binds the stream's sockets to the source address routed at start
fn has_network_path_changed(state: &PathState) -> bool {
    let Some(path) = &state.path else { return false };
    if get_interface_index(path.local) != path.interface {
        return true;
    }
    get_local_address_to_host(&path.peer.ip().to_string(), path.peer.port())
        .is_some_and(|(local, _)| get_interface_index(local) != path.interface)
}

fn request_reconnect(state: &mut PathState) {
    if state.reconnecting {
        return;
    }
    state.reconnecting = true;
    if let Some(path) = &state.path {
        let interface = path.interface.map_or(-1, |i| i as i64);
        info!("Network path to the host changed (was {} on interface {interface}); reconnecting", path.local);
    }
    push_user_event(UserEvent::NetworkPathChanged, std::ptr::null_mut());
}

pub fn start_network_path_watcher() -> Option<JoinHandle<()>> {
    let mut state = lock_path_state();
    state.path.as_ref()?.interface?;
    state.stop_watcher = false;
    drop(state);
    let watcher = std::thread::Builder::new().name("Network Path".into()).spawn(|| {
        let mut state = lock_path_state();
        loop {
            let (next, wait) = PATH_WATCHER_WAKE
                .wait_timeout_while(state, Duration::from_secs(1), |s| !s.stop_watcher)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
            if !wait.timed_out() {
                return;
            }
            if has_network_path_changed(&state) {
                request_reconnect(&mut state);
                return;
            }
        }
    });
    watcher.ok()
}

pub fn stop_network_path_watcher(watcher: &mut Option<JoinHandle<()>>) {
    let Some(watcher) = watcher.take() else { return };
    lock_path_state().stop_watcher = true;
    PATH_WATCHER_WAKE.notify_all();
    let _ = watcher.join();
}

pub fn reconnect_if_network_path_changed() -> bool {
    let mut state = lock_path_state();
    // Sockets on a removed interface fail a moment before the OS moves the route
    for _ in 0..12 {
        if state.reconnecting {
            return true;
        }
        if has_network_path_changed(&state) {
            request_reconnect(&mut state);
            return true;
        }
        drop(state);
        std::thread::sleep(Duration::from_millis(250));
        state = lock_path_state();
    }
    state.reconnecting
}

pub fn finish_reconnect() {
    lock_path_state().reconnecting = false;
}

pub fn get_reachability(host: &str, port: u16) -> Reachability {
    let Some(peer) = (host, port).to_socket_addrs().ok().and_then(|mut addrs| addrs.next()) else {
        return Reachability::Unknown;
    };
    let Ok(stream) = TcpStream::connect_timeout(&peer, Duration::from_secs(3)) else {
        return Reachability::Unknown;
    };
    let (Ok(local), Ok(peer)) = (stream.local_addr(), stream.peer_addr()) else {
        return Reachability::Unknown;
    };
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    let Some(nic) = interfaces.iter().find(|nic| nic.is_oper_up() && nic.ip() == local.ip()) else {
        warn!("No match found for address: {}", local.ip());
        return Reachability::Unknown;
    };
    let link = get_link_info(nic);
    info!("Found matching interface: {} {} (point-to-point: {})", nic.name, link.hardware_address, nic.is_p2p());
    info!("Interface Type: {}", link.kind);
    info!("Interface MTU: {}", link.mtu);

    let is_vpn = VPN_LINK_KINDS.contains(&link.kind)
        // Treat MTUs under 1500 as likely VPNs
        || (link.mtu != 0 && link.mtu < 1500)
        // Treat point-to-point links as likely VPNs. This check detects OpenVPN on Unix-like OSes.
        || nic.is_p2p()
        // OpenVPN TAP interfaces have a MAC address starting with 00:FF on Windows
        || link.hardware_address.to_ascii_uppercase().starts_with("00:FF")
        || nic.name.starts_with("ZeroTier")
        || nic.name.contains("VPN");
    let prefix = match &nic.addr {
        if_addrs::IfAddr::V4(addr) => addr.prefixlen,
        if_addrs::IfAddr::V6(addr) => addr.prefixlen,
    };
    if is_vpn {
        Reachability::Vpn
    } else if is_in_subnet(local.ip(), peer.ip(), prefix) {
        Reachability::Lan
    } else {
        Reachability::Unknown
    }
}

fn is_in_subnet(a: IpAddr, b: IpAddr, prefix: u8) -> bool {
    match (a, b) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let mask = u32::MAX.checked_shl(32 - prefix as u32).unwrap_or(0);
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let mask = u128::MAX.checked_shl(128 - prefix as u32).unwrap_or(0);
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

// IFT_PPP, IFT_GIF and IFT_STF (net/if_types.h)
#[cfg(target_os = "macos")]
const VPN_LINK_KINDS: [u32; 3] = [0x17, 0x37, 0xd7];
// IF_TYPE_PPP, IF_TYPE_PROP_VIRTUAL (WireGuard) and IF_TYPE_TUNNEL (ipifcons.h)
#[cfg(windows)]
const VPN_LINK_KINDS: [u32; 3] = [23, 53, 131];
// ARPHRD_PPP, ARPHRD_TUNNEL, ARPHRD_TUNNEL6 and ARPHRD_NONE (WireGuard and TUN, linux/if_arp.h)
#[cfg(target_os = "linux")]
const VPN_LINK_KINDS: [u32; 4] = [512, 768, 769, 0xfffe];

#[derive(Default)]
struct LinkInfo {
    kind: u32,
    mtu: u32,
    hardware_address: String,
}

#[cfg(target_os = "macos")]
fn get_link_info(nic: &if_addrs::Interface) -> LinkInfo {
    let mut info = LinkInfo::default();
    let mut addrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
        return info;
    }
    let mut cursor = addrs;
    while let Some(ifa) = unsafe { cursor.as_ref() } {
        cursor = ifa.ifa_next;
        let is_link = unsafe { ifa.ifa_addr.as_ref() }.is_some_and(|a| a.sa_family as i32 == libc::AF_LINK);
        if !is_link || ifa.ifa_data.is_null() || unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_bytes() != nic.name.as_bytes() {
            continue;
        }
        let data = unsafe { &*ifa.ifa_data.cast::<libc::if_data>() };
        let link = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_dl>() };
        // sdl_data holds the name, then the address; the struct declares less than it may carry
        let address = unsafe { std::slice::from_raw_parts(link.sdl_data.as_ptr().add(link.sdl_nlen as usize).cast::<u8>(), link.sdl_alen as usize) };
        info = LinkInfo {
            kind: data.ifi_type as u32,
            mtu: data.ifi_mtu,
            hardware_address: address.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"),
        };
        break;
    }
    unsafe { libc::freeifaddrs(addrs) };
    info
}

#[cfg(windows)]
fn get_link_info(nic: &if_addrs::Interface) -> LinkInfo {
    use windows::Win32::NetworkManagement::IpHelper::{GetIfEntry2, MIB_IF_ROW2};

    let mut row = MIB_IF_ROW2 { InterfaceIndex: nic.index.unwrap_or(0), ..Default::default() };
    if unsafe { GetIfEntry2(&mut row) }.is_err() {
        return LinkInfo::default();
    }
    let address = &row.PhysicalAddress[..(row.PhysicalAddressLength as usize).min(row.PhysicalAddress.len())];
    LinkInfo { kind: row.Type, mtu: row.Mtu, hardware_address: address.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":") }
}

#[cfg(target_os = "linux")]
fn get_link_info(nic: &if_addrs::Interface) -> LinkInfo {
    let read = |file| {
        std::fs::read_to_string(format!("/sys/class/net/{}/{file}", nic.name)).map_or(String::new(), |text| text.trim().to_string())
    };
    LinkInfo { kind: read("type").parse().unwrap_or(0), mtu: read("mtu").parse().unwrap_or(0), hardware_address: read("address") }
}
