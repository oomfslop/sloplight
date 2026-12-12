use std::ffi::{c_int, c_void};

#[cfg(not(windows))]
pub use libc::{sockaddr_storage, socklen_t as SockaddrLen};
#[cfg(windows)]
pub use windows_sys::Win32::Networking::WinSock::{
    SOCKADDR_STORAGE as sockaddr_storage, SOCKET as Socket,
};

#[cfg(not(windows))]
pub type Socket = c_int;
#[cfg(windows)]
pub type SockaddrLen = c_int;

pub const ENET_PEER_STATE_CONNECTED: c_int = 5;
pub const ENET_PEER_STATE_DISCONNECT_LATER: c_int = 6;
pub const ENET_PEER_STATE_ACKNOWLEDGING_DISCONNECT: c_int = 8;

pub const ENET_PEER_TIMEOUT_LIMIT: u32 = 32;

pub const ENET_PACKET_FLAG_RELIABLE: u32 = 1;
pub const ENET_PACKET_FLAG_UNSEQUENCED: u32 = 1 << 1;

pub const ENET_HOST_DEFAULT_MTU: usize = 900;
pub const ENET_PEER_PACKET_LOSS_SCALE: u32 = 1 << 16;

pub const ENET_SOCKET_WAIT_RECEIVE: u32 = 1 << 1;
pub const ENET_SOCKOPT_QOS: c_int = 11;

pub const ENET_PROTOCOL_COMMAND_DISCONNECT: u8 = 4;
pub const ENET_PROTOCOL_COMMAND_MASK: u8 = 0x0F;
pub const ENET_PROTOCOL_HEADER_FLAG_COMPRESSED: u16 = 1 << 14;
pub const ENET_PROTOCOL_HEADER_FLAG_SENT_TIME: u16 = 1 << 15;
pub const ENET_PROTOCOL_HEADER_FLAG_MASK: u16 =
    ENET_PROTOCOL_HEADER_FLAG_COMPRESSED | ENET_PROTOCOL_HEADER_FLAG_SENT_TIME;
pub const ENET_PROTOCOL_HEADER_SESSION_MASK: u16 = 3 << 12;
pub const ENET_PROTOCOL_HEADER_SESSION_SHIFT: u16 = 12;

pub const ENET_TIME_OVERFLOW: u32 = 86400000;

pub const fn is_enet_time_less(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) >= ENET_TIME_OVERFLOW
}

pub const fn get_enet_time_difference(a: u32, b: u32) -> u32 {
    if a.wrapping_sub(b) >= ENET_TIME_OVERFLOW {
        b.wrapping_sub(a)
    } else {
        a.wrapping_sub(b)
    }
}

pub const ENET_EVENT_TYPE_NONE: c_int = 0;
pub const ENET_EVENT_TYPE_CONNECT: c_int = 1;
pub const ENET_EVENT_TYPE_DISCONNECT: c_int = 2;
pub const ENET_EVENT_TYPE_RECEIVE: c_int = 3;

#[repr(C)]
pub struct ENetListNode {
    pub next: *mut ENetListNode,
    pub previous: *mut ENetListNode,
}

#[repr(C)]
pub struct ENetList {
    pub sentinel: ENetListNode,
}

// Only the leading fields of enet.h's ENetHost; only ever used behind a pointer from ENet
#[repr(C)]
pub struct ENetHost {
    pub socket: Socket,
    pub wildcard_bind: c_int,
    pub address: ENetAddress,
    pub incoming_bandwidth: u32,
    pub outgoing_bandwidth: u32,
    pub bandwidth_throttle_epoch: u32,
    pub mtu: u32,
    pub random_seed: u32,
    pub recalculate_bandwidth_limits: c_int,
    pub peers: *mut ENetPeer,
    pub peer_count: usize,
    pub channel_limit: usize,
    pub service_time: u32,
    pub dispatch_queue: ENetList,
    pub total_queued: u32,
    pub packet_size: usize,
    pub header_flags: u16,
    // ENetProtocol is a packed 48-byte union, ENET_PROTOCOL_MAXIMUM_PACKET_COMMANDS of them
    pub commands: [[u8; 48]; 32],
    pub command_count: usize,
    // ENetBuffer is two pointer-sized fields, ENET_BUFFER_MAXIMUM of them
    pub buffers: [[usize; 2]; 65],
    pub buffer_count: usize,
    pub checksum: Option<unsafe extern "C" fn(buffers: *const c_void, buffer_count: usize) -> u32>,
    pub compressor: [*mut c_void; 4],
    pub packet_data: [[u8; 4096]; 2],
    pub received_peer_address: ENetAddress,
    pub received_local_address: ENetAddress,
    pub received_data: *mut u8,
    pub received_data_length: usize,
    pub total_sent_data: u32,
    pub total_sent_packets: u32,
    pub total_received_data: u32,
    pub total_received_packets: u32,
    pub intercept:
        Option<unsafe extern "C" fn(host: *mut ENetHost, event: *mut ENetEvent) -> c_int>,
}

#[repr(C)]
pub struct ENetPacket {
    pub reference_count: usize,
    pub flags: u32,
    pub data: *mut u8,
    pub data_length: usize,
    pub free_callback: Option<unsafe extern "C" fn(packet: *mut ENetPacket)>,
    pub user_data: *mut c_void,
}

#[repr(C)]
pub struct ENetAddress {
    pub address_length: SockaddrLen,
    pub address: sockaddr_storage,
}

// Only the leading fields of enet.h's ENetPeer; only ever used behind a pointer from ENet
#[repr(C)]
pub struct ENetPeer {
    pub dispatch_list: [*mut c_void; 2],
    pub host: *mut ENetHost,
    pub outgoing_peer_id: u16,
    pub incoming_peer_id: u16,
    pub connect_id: u32,
    pub outgoing_session_id: u8,
    pub incoming_session_id: u8,
    pub address: ENetAddress,
    pub local_address: ENetAddress,
    pub data: *mut c_void,
    pub state: c_int,
    pub channels: *mut c_void,
    pub channel_count: usize,
    pub incoming_bandwidth: u32,
    pub outgoing_bandwidth: u32,
    pub incoming_bandwidth_throttle_epoch: u32,
    pub outgoing_bandwidth_throttle_epoch: u32,
    pub incoming_data_total: u32,
    pub outgoing_data_total: u32,
    pub last_send_time: u32,
    pub last_receive_time: u32,
    pub next_timeout: u32,
    pub earliest_timeout: u32,
    pub packet_loss_epoch: u32,
    pub packets_sent: u32,
    pub packets_lost: u32,
    pub packet_loss: u32,
    pub packet_loss_variance: u32,
    pub packet_throttle: u32,
    pub packet_throttle_limit: u32,
    pub packet_throttle_counter: u32,
    pub packet_throttle_epoch: u32,
    pub packet_throttle_acceleration: u32,
    pub packet_throttle_deceleration: u32,
    pub packet_throttle_interval: u32,
    pub ping_interval: u32,
    pub timeout_limit: u32,
    pub timeout_minimum: u32,
    pub timeout_maximum: u32,
    pub last_round_trip_time: u32,
    pub lowest_round_trip_time: u32,
    pub last_round_trip_time_variance: u32,
    pub highest_round_trip_time_variance: u32,
    pub round_trip_time: u32,
    pub round_trip_time_variance: u32,
    pub mtu: u32,
    pub window_size: u32,
    pub reliable_data_in_transit: u32,
    pub outgoing_reliable_sequence_number: u16,
    pub acknowledgements: ENetList,
    pub sent_reliable_commands: ENetList,
}

#[repr(C)]
pub struct ENetOutgoingCommand {
    pub outgoing_command_list: ENetListNode,
    pub reliable_sequence_number: u16,
    pub unreliable_sequence_number: u16,
    pub sent_time: u32,
    pub round_trip_timeout: u32,
    pub queue_time: u32,
    pub fragment_offset: u32,
    pub fragment_length: u16,
    pub send_attempts: u16,
    pub command: [u8; 48],
    pub packet: *mut ENetPacket,
}

#[repr(C)]
pub struct ENetEvent {
    pub event_type: c_int,
    pub peer: *mut ENetPeer,
    pub channel_id: u8,
    pub data: u32,
    pub packet: *mut ENetPacket,
}

unsafe extern "C" {
    pub fn enet_address_set_address(
        address: *mut ENetAddress,
        addr: *mut sockaddr_storage,
        addrlen: SockaddrLen,
    ) -> c_int;
    pub fn enet_address_set_port(address: *mut ENetAddress, port: u16) -> c_int;
    pub fn enet_packet_create(
        data: *const c_void,
        data_length: usize,
        flags: u32,
    ) -> *mut ENetPacket;
    pub fn enet_host_create(
        address_family: c_int,
        address: *const ENetAddress,
        peer_count: usize,
        channel_limit: usize,
        incoming_bandwidth: u32,
        outgoing_bandwidth: u32,
    ) -> *mut ENetHost;
    pub fn enet_host_destroy(host: *mut ENetHost);
    pub fn enet_host_connect(
        host: *mut ENetHost,
        address: *const ENetAddress,
        channel_count: usize,
        data: u32,
    ) -> *mut ENetPeer;
    pub fn enet_host_flush(host: *mut ENetHost);
    pub fn enet_peer_send(peer: *mut ENetPeer, channel_id: u8, packet: *mut ENetPacket) -> c_int;
    pub fn enet_peer_reset(peer: *mut ENetPeer);
    pub fn enet_peer_timeout(
        peer: *mut ENetPeer,
        timeout_limit: u32,
        timeout_minimum: u32,
        timeout_maximum: u32,
    );
    pub fn enet_address_equal(address1: *mut ENetAddress, address2: *mut ENetAddress) -> c_int;
    pub fn enet_socket_set_option(socket: Socket, option: c_int, value: c_int) -> c_int;
    pub fn enet_socket_wait(socket: Socket, condition: *mut u32, timeout: u32) -> c_int;
    pub fn enet_packet_destroy(packet: *mut ENetPacket);
    pub fn enet_host_service(host: *mut ENetHost, event: *mut ENetEvent, timeout: u32) -> c_int;
    pub fn enet_peer_disconnect_now(peer: *mut ENetPeer, data: u32);
    pub fn enet_peer_disconnect_later(peer: *mut ENetPeer, data: u32);
    pub fn enet_initialize() -> c_int;
    pub fn enet_deinitialize();
}
