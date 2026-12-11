use std::error::Error;
use std::ffi::{CStr, c_char};
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use igd_next::{
    AddPortError, Gateway, GetGenericPortMappingEntryError, PortMappingEntry, PortMappingProtocol,
    RemovePortError, SearchOptions, search_gateway, search_ipv6_firewall_gateway,
};
use log::{debug, error, info, warn};

const LEASE_SECONDS: u32 = 3600;

#[repr(C)]
pub struct RawMapping {
    description: *const c_char,
    port: u16,
    tcp: bool,
}

pub struct Mapping {
    description: String,
    port: u16,
    protocol: PortMappingProtocol,
}

impl From<&RawMapping> for Mapping {
    fn from(raw: &RawMapping) -> Self {
        Self {
            description: unsafe { CStr::from_ptr(raw.description) }
                .to_string_lossy()
                .into_owned(),
            port: raw.port,
            protocol: if raw.tcp {
                PortMappingProtocol::TCP
            } else {
                PortMappingProtocol::UDP
            },
        }
    }
}

pub struct PortMapper {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PortMapper {
    pub fn start(mappings: Vec<Mapping>, open_ipv6: bool) -> Self {
        let (stop, stopped) = channel();
        let thread = thread::Builder::new()
            .name("upnp".into())
            .spawn(move || maintain_mappings(&mappings, open_ipv6, &stopped))
            .expect("failed to start the UPnP thread");
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for PortMapper {
    fn drop(&mut self) {
        self.stop.take();
        let _ = self.thread.take().unwrap().join();
    }
}

fn is_stopped(stopped: &Receiver<()>) -> bool {
    stopped.try_recv() == Err(TryRecvError::Disconnected)
}

fn maintain_mappings(mappings: &[Mapping], open_ipv6: bool, stopped: &Receiver<()>) {
    let mut mapped: Option<Gateway> = None;
    loop {
        match find_gateway() {
            Ok((gateway, local_ip)) => {
                debug!("Found UPnP gateway: {gateway}");
                let (entries, indefinite) = read_entries(&gateway);
                for mapping in mappings.iter().take_while(|_| !is_stopped(stopped)) {
                    map_port(&gateway, &entries, indefinite, local_ip, mapping);
                }
                if mapped.is_none() {
                    info!("Completed UPnP port mappings to {local_ip} via {gateway}");
                }
                if open_ipv6 {
                    match open_pinholes(mappings, stopped) {
                        Ok(()) if mapped.is_none() => {
                            info!("Successfully opened IPv6 pinholes on the gateway")
                        }
                        Ok(()) => {}
                        Err(e) => debug!("Couldn't open IPv6 pinholes: {e}"),
                    }
                }
                mapped = Some(gateway);
            }
            Err(e) => {
                warn!("Couldn't find a UPnP gateway: {e}");
                mapped = None;
            }
        }

        // Mappings get lost when the router reboots or its address changes
        if stopped.recv_timeout(Duration::from_secs(120)) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }

    let Some(gateway) = mapped else { return };
    info!("Unmapping UPnP ports...");
    for Mapping { port, protocol, .. } in mappings {
        match gateway.remove_port(*protocol, *port) {
            Ok(()) | Err(RemovePortError::NoSuchPortMapping) => {
                debug!("Successfully unmapped {protocol} {port}")
            }
            Err(e) => warn!("Failed to unmap {protocol} {port}: {e}"),
        }
    }
}

fn get_local_ip(remote: SocketAddr) -> io::Result<IpAddr> {
    let any = if remote.is_ipv4() {
        IpAddr::from([0u8; 4])
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let socket = UdpSocket::bind((any, 0))?;
    socket.connect(remote)?;
    Ok(socket.local_addr()?.ip())
}

fn find_gateway() -> Result<(Gateway, IpAddr), igd_next::SearchError> {
    let mut options = SearchOptions::default();
    // Otherwise Windows may send the search through a virtual adapter
    options.bind_addr = (get_local_ip(([192, 0, 2, 1], 9).into())?, 0).into();
    options.timeout = Some(Duration::from_secs(5));
    let gateway = search_gateway(options)?;
    let local_ip = get_local_ip(gateway.addr)?;
    Ok((gateway, local_ip))
}

/// The second value is whether the gateway looks too old to support leases.
fn read_entries(gateway: &Gateway) -> (Vec<PortMappingEntry>, bool) {
    let mut entries = Vec::new();
    for index in 0..1000 {
        match gateway.get_generic_port_mapping_entry(index) {
            Ok(entry) => entries.push(entry),
            Err(GetGenericPortMappingEntryError::RequestError(e)) if index == 0 => {
                error!("Failed to read UPnP port mappings: {e}");
                return (entries, true);
            }
            Err(_) => break,
        }
    }
    (entries, false)
}

fn map_port(
    gateway: &Gateway,
    entries: &[PortMappingEntry],
    indefinite: bool,
    local_ip: IpAddr,
    mapping: &Mapping,
) {
    let Mapping {
        description,
        port,
        protocol,
    } = mapping;
    if let Some(entry) = entries
        .iter()
        .find(|e| e.external_port == *port && e.protocol == *protocol)
    {
        if entry.internal_client == local_ip.to_string() {
            if entry.lease_duration == 0 {
                debug!("Static UPnP mapping found for {protocol} {port}");
                return;
            }
        } else {
            warn!(
                "UPnP conflict on {protocol} {port} with {}",
                entry.internal_client
            );
            if let Err(e) = gateway.remove_port(*protocol, *port) {
                error!("Unable to delete the conflicting UPnP port mapping: {e}");
                return;
            }
        }
    }

    let add = |lease| {
        gateway.add_port(
            *protocol,
            *port,
            SocketAddr::new(local_ip, *port),
            lease,
            description,
        )
    };
    let result: Result<(), AddPortError> = if indefinite {
        add(0)
    } else {
        add(LEASE_SECONDS).or_else(|e| {
            debug!("Trying a static UPnP mapping after a failure: {e}");
            add(0)
        })
    };
    match result {
        Ok(()) => debug!("Successfully mapped {protocol} {port}"),
        Err(e) => error!("Failed to map {protocol} {port}: {e}"),
    }
}

fn open_pinholes(mappings: &[Mapping], stopped: &Receiver<()>) -> Result<(), Box<dyn Error>> {
    let mut options = SearchOptions::default();
    options.bind_addr = (
        get_local_ip((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9).into())?,
        0,
    )
        .into();
    options.broadcast_address = (Ipv6Addr::new(0xff05, 0, 0, 0, 0, 0, 0, 0xc), 1900).into();
    options.timeout = Some(Duration::from_secs(5));
    let gateway = search_ipv6_firewall_gateway(options)?;
    let IpAddr::V6(local_ip) = get_local_ip(gateway.addr)? else {
        unreachable!()
    };

    let status = gateway.get_firewall_status()?;
    debug!(
        "UPnP IPv6 firewall enabled: {}, pinholes allowed: {}",
        status.firewall_enabled, status.inbound_pinhole_allowed
    );
    if !status.inbound_pinhole_allowed {
        return Err(igd_next::PinholeError::InboundPinholeNotAllowed.into());
    }
    let mut failure = None;
    for Mapping { port, protocol, .. } in mappings.iter().take_while(|_| !is_stopped(stopped)) {
        match gateway.add_pinhole(
            *protocol,
            SocketAddrV6::new(local_ip, *port, 0, 0),
            LEASE_SECONDS,
        ) {
            Ok(_) => debug!("Successfully opened a pinhole for {protocol} {port}"),
            Err(e) => failure = Some(e),
        }
    }
    failure.map_or(Ok(()), |e| Err(e.into()))
}
