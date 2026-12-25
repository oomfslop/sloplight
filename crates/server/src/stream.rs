use std::collections::HashMap;
use std::ffi::c_int;
use std::io::{self, IoSlice};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, Weak};
use std::time::{Duration, Instant};
use std::{mem, ptr, thread};

use aes::Aes128;
use aes_gcm::aead::consts::U16;
use aes_gcm::{AeadInPlace, Aes128Gcm, AesGcm, KeyInit};
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockEncryptMut, KeyIvInit};
use enet::*;
use log::{debug, error, info, trace, warn};
use socket2::{Domain, MsgHdr, Protocol, SockAddr, Socket, Type};
use tokio::sync::Notify;

use crate::network::{AUDIO_PORT, CONTROL_PORT, VIDEO_PORT, get_bind_address, map_port};
use crate::session;

mod frames;
pub mod qos;
pub mod route;
mod video;

pub use frames::Frames;
use video::{Pacer, Sender, Video};
pub use video::{VideoConfig, VideoStats};

const VIDEO: usize = 0;
const AUDIO: usize = 1;

const ENCRYPTED: u16 = 0x0001;
const START_A: u16 = 0x0305;
const START_B: u16 = 0x0307;
const INVALIDATE_REF_FRAMES: u16 = 0x0301;
const LOSS_STATS: u16 = 0x0201;
const INPUT_DATA: u16 = 0x0206;
const TERMINATION: u16 = 0x0109;
const LEGACY_TERMINATION: u16 = 0x0100;
const PERIODIC_PING: u16 = 0x0200;
const REQUEST_IDR_FRAME: u16 = 0x0302;
const FRAME_FEC_STATUS: u16 = 0x5502;

const ML_FF_SESSION_ID_V1: c_int = 0x02;
const SS_ENC_CONTROL_V2: u32 = 0x01;
pub const SS_ENC_VIDEO: u32 = 0x02;
const SS_ENC_AUDIO: u32 = 0x04;
const HAPTICS_CHANNEL: u8 = 0x08;

const AUDIO_DATA_SHARDS: usize = 4;
const AUDIO_FEC_SHARDS: usize = 2;
const AUDIO_SHARD_SIZE: usize = 4096 + 16;
// Nvidia's audio FEC uses OpenFEC's parity matrix, not the one nanors computes
const AUDIO_PARITY: [u8; 8] = [0x77, 0x40, 0x38, 0x0e, 0xc7, 0xa7, 0x0d, 0x6c];

#[repr(C)]
struct ReedSolomon {
    ds: c_int,
    ps: c_int,
    ts: c_int,
    p: [u8; 0],
}

unsafe extern "C" {
    fn reed_solomon_init();
    static mut reed_solomon_new_fn: Option<unsafe extern "C" fn(c_int, c_int) -> *mut ReedSolomon>;
    static mut reed_solomon_release_fn: Option<unsafe extern "C" fn(*mut ReedSolomon)>;
    static mut reed_solomon_encode_fn:
        Option<unsafe extern "C" fn(*mut ReedSolomon, *mut *mut u8, c_int, c_int) -> c_int>;
}

/// Before any stream: chooses the error correction for this CPU
pub fn init() {
    unsafe { reed_solomon_init() };
}

fn create_audio_fec() -> *mut ReedSolomon {
    unsafe {
        let rs =
            reed_solomon_new_fn.unwrap()(AUDIO_DATA_SHARDS as c_int, AUDIO_FEC_SHARDS as c_int);
        ptr::copy_nonoverlapping(
            AUDIO_PARITY.as_ptr(),
            ptr::addr_of_mut!((*rs).p).cast(),
            AUDIO_PARITY.len(),
        );
        rs
    }
}

pub enum Event<'a> {
    Connected,
    Disconnected,
    Stop,
    RequestIdr,
    InvalidateRefFrames(i64, i64),
    Loss(i64),
    Input(&'a [u8]),
    /// The session left the stream after it was asked to stop
    Ended,
    /// The session left because the stream ended
    Shutdown,
}

/// Called on the control thread
pub trait Handler {
    /// How many milliseconds to wait for the clients at most, None to end the stream
    fn tick(&mut self) -> Option<u32>;
    fn handle(&mut self, session: &Session, event: Event);
}

pub struct SessionConfig<'a> {
    pub key: [u8; 16],
    pub iv: [u8; 16],
    pub ping_payload: &'a str,
    pub peer_address: &'a str,
    pub connect_data: u32,
    pub control_protocol_type: c_int,
    pub encryption_flags: u32,
    pub ml_feature_flags: c_int,
    pub audio_packet_duration: u32,
    pub ping_timeout: Duration,
    pub peer_timeout_ms: u32,
    pub bitrate_kbps: c_int,
    pub video: VideoConfig,
}

pub struct Stream {
    host: *mut ENetHost,
    sockets: [Socket; 2],
    control_port: u16,
    sessions: Mutex<Vec<Arc<Session>>>,
    leftover_peers: Mutex<Vec<usize>>,
    received: [AtomicU64; 2],
    stop_receiving: Notify,
    stopping: AtomicBool,
    sender: Mutex<Sender>,
    pub frames: Arc<Frames>,
    /// When the video RTP timestamps are 0
    epoch: Instant,
}

// The ENet host is only used by the control thread, and dropped after it ended
unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        for &peer in self.leftover_peers.get_mut().unwrap().iter() {
            unsafe { enet_peer_disconnect_now(peer as *mut ENetPeer, 0) };
        }
        unsafe { enet_host_destroy(self.host) };
    }
}

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

pub struct Session {
    /// Never reused, so late frames can't reach another session
    pub id: usize,
    owner: Weak<session::Session>,
    stream: Arc<Stream>,
    key: [u8; 16],
    ping_payload: Vec<u8>,
    peer_address: String,
    peer_ip: Option<IpAddr>,
    connect_data: u32,
    session_id_v1: bool,
    encrypted: bool,
    control_v2: bool,
    audio_encrypted: bool,
    ping_timeout: Duration,
    peer_timeout_ms: u32,
    stop: AtomicU8,
    waiting: [AtomicBool; 2],
    addresses: Mutex<Addresses>,
    pinged: Condvar,
    control: Mutex<Control>,
    audio: Mutex<Audio>,
    video_config: VideoConfig,
    video: Mutex<Video>,
    pacer: Mutex<Option<Pacer>>,
    pub video_stats: VideoStats,
}

// The peer, the RTP and the Reed-Solomon state are behind locks
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

#[derive(Default, Clone, Copy)]
struct Addresses {
    peers: [Option<SocketAddr>; 2],
    local: Option<IpAddr>,
}

struct Control {
    peer: *mut ENetPeer,
    deadline: Instant,
    received_baseline: Option<u32>,
    sequence: u32,
    legacy_input_iv: [u8; 16],
    gcm12: Aes128Gcm,
    gcm16: AesGcm<Aes128, U16>,
    buffer: Vec<u8>,
}

struct Audio {
    sequence: u16,
    timestamp: u32,
    packet_duration: u32,
    avri_key_id: u32,
    base_sequence: u16,
    base_timestamp: u32,
    shards: Box<[[u8; AUDIO_SHARD_SIZE]; AUDIO_DATA_SHARDS + AUDIO_FEC_SHARDS]>,
    rs: *mut ReedSolomon,
}

impl Drop for Audio {
    fn drop(&mut self) {
        if let Some(release) = unsafe { reed_solomon_release_fn } {
            unsafe { release(self.rs) };
        }
    }
}

fn to_socket_address(address: &ENetAddress) -> Option<SocketAddr> {
    let length = (address.address_length as usize).min(mem::size_of_val(&address.address));
    let (_, address) = unsafe {
        SockAddr::try_init(|storage, len| {
            ptr::copy_nonoverlapping(
                ptr::from_ref(&address.address).cast::<u8>(),
                storage.cast::<u8>(),
                length,
            );
            *len = length as _;
            Ok(())
        })
    }
    .ok()?;
    address.as_socket()
}

fn read<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..offset + N)?.try_into().ok()
}

/// The epoch of the last stream's video RTP timestamps
static VIDEO_EPOCH: Mutex<Option<Instant>> = Mutex::new(None);

/// Now on the clock of the video frames' RTP timestamps, which lets a client match window layouts to
/// the frames that show them
#[cfg(windows)]
pub fn get_video_clock() -> u32 {
    VIDEO_EPOCH.lock().unwrap().map_or(0, |epoch| {
        video::round_to_rtp(epoch.elapsed().as_nanos() as i128)
    })
}

pub fn bind() -> Result<Arc<Stream>, String> {
    let address = get_bind_address();
    let [control_port, video_port, audio_port] =
        [CONTROL_PORT, VIDEO_PORT, AUDIO_PORT].map(map_port);
    static ENET: Once = Once::new();
    ENET.call_once(|| unsafe {
        enet_initialize();
    });

    let epoch = Instant::now();
    *VIDEO_EPOCH.lock().unwrap() = Some(epoch);
    let ip: IpAddr = address
        .parse()
        .map_err(|_| format!("Invalid bind address: {address}"))?;

    let control_address = SocketAddr::new(ip, control_port);
    let control = SockAddr::from(control_address);
    let mut enet_address: ENetAddress = unsafe { mem::zeroed() };
    let host = unsafe {
        enet_address_set_address(
            &mut enet_address,
            control.as_ptr().cast_mut().cast(),
            control.len() as _,
        );
        enet_host_create(
            Domain::for_address(control_address).into(),
            &enet_address,
            128,
            0,
            0,
            0,
        )
    };
    if host.is_null() {
        return Err(format!(
            "Couldn't bind Control server to port [{control_port}], likely another process already bound to the port"
        ));
    }
    // On Windows ENet keeps one qWAVE handle for all its hosts, and only closes it when QoS is disabled
    for enabled in [0, 1] {
        unsafe { enet_socket_set_option((*host).socket, ENET_SOCKOPT_QOS, enabled) };
    }

    let open = |port: u16, name: &str| -> Result<Socket, String> {
        let address = SocketAddr::new(ip, port);
        let socket = Socket::new(
            Domain::for_address(address),
            Type::DGRAM,
            Some(Protocol::UDP),
        )
        .map_err(|e| format!("Couldn't open socket for {name} server: {e}"))?;
        if port == video_port && socket.set_send_buffer_size(1024 * 1024).is_err() {
            error!("Failed to set video socket send buffer size (SO_SENDBUF)");
        }
        socket
            .bind(&address.into())
            .and_then(|()| socket.set_nonblocking(true))
            .map_err(|e| format!("Couldn't bind {name} server to port [{port}]: {e}"))?;
        Ok(socket)
    };
    let sockets = match (open(video_port, "Video"), open(audio_port, "Audio")) {
        (Ok(video), Ok(audio)) => [video, audio],
        (Err(e), _) | (_, Err(e)) => {
            unsafe { enet_host_destroy(host) };
            return Err(e);
        }
    };

    Ok(Arc::new(Stream {
        host,
        sockets,
        control_port,
        sessions: Mutex::default(),
        leftover_peers: Mutex::default(),
        received: Default::default(),
        stop_receiving: Notify::new(),
        stopping: AtomicBool::new(false),
        sender: Mutex::new(Sender::new()),
        frames: Arc::default(),
        epoch,
    }))
}

impl Stream {
    pub fn socket(&self, video: bool) -> &Socket {
        &self.sockets[if video { VIDEO } else { AUDIO }]
    }

    pub fn add_session(
        self: &Arc<Self>,
        config: SessionConfig,
        owner: Weak<session::Session>,
    ) -> Arc<Session> {
        let SessionConfig { key, iv, .. } = config;
        let audio_encrypted = config.encryption_flags & SS_ENC_AUDIO != 0;
        let session = Arc::new(Session {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            owner,
            stream: self.clone(),
            key,
            ping_payload: config.ping_payload.into(),
            peer_ip: config.peer_address.parse().ok(),
            peer_address: config.peer_address.into(),
            connect_data: config.connect_data,
            session_id_v1: config.ml_feature_flags & ML_FF_SESSION_ID_V1 != 0,
            encrypted: config.control_protocol_type == 13,
            control_v2: config.encryption_flags & SS_ENC_CONTROL_V2 != 0,
            audio_encrypted,
            ping_timeout: config.ping_timeout,
            peer_timeout_ms: config.peer_timeout_ms,
            stop: AtomicU8::new(0),
            waiting: Default::default(),
            addresses: Mutex::default(),
            pinged: Condvar::new(),
            control: Mutex::new(Control {
                peer: ptr::null_mut(),
                deadline: Instant::now() + config.ping_timeout,
                received_baseline: None,
                sequence: 0,
                legacy_input_iv: iv,
                gcm12: Aes128Gcm::new(&key.into()),
                gcm16: AesGcm::new(&key.into()),
                buffer: Vec::new(),
            }),
            audio: Mutex::new(Audio {
                sequence: 0,
                timestamp: 0,
                packet_duration: config.audio_packet_duration,
                avri_key_id: u32::from_be_bytes(iv[..4].try_into().unwrap()),
                base_sequence: 0,
                base_timestamp: 0,
                shards: vec![[0; AUDIO_SHARD_SIZE]; AUDIO_DATA_SHARDS + AUDIO_FEC_SHARDS]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap(),
                rs: create_audio_fec(),
            }),
            video: Mutex::new(Video::new(
                (config.encryption_flags & SS_ENC_VIDEO != 0).then(|| Aes128Gcm::new(&key.into())),
            )),
            pacer: Mutex::new(config.video.adaptive_pacing.then(Pacer::new)),
            video_stats: VideoStats::new(config.bitrate_kbps),
            video_config: config.video,
        });
        debug!(
            "Expecting incoming session connections from {}",
            session.peer_address
        );
        self.sessions.lock().unwrap().push(session.clone());
        session
    }

    pub fn get_sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().clone()
    }

    pub fn find_session(&self, id: usize) -> Option<Arc<Session>> {
        let sessions = self.sessions.lock().unwrap();
        sessions.iter().find(|session| session.id == id).cloned()
    }

    fn remove_session(&self, session: &Arc<Session>) {
        self.sessions
            .lock()
            .unwrap()
            .retain(|s| !Arc::ptr_eq(s, session));
    }

    pub fn stop_receiving(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stop_receiving.notify_one();
    }

    pub fn receive(&self) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        runtime.block_on(async {
            let [video, audio] = self.sockets.each_ref().map(|socket| {
                tokio::net::UdpSocket::from_std(socket.try_clone().unwrap().into()).unwrap()
            });
            let mut buffers = [[0u8; 2048]; 2];
            loop {
                let [video_buffer, audio_buffer] = &mut buffers;
                let (kind, result) = tokio::select! {
                    result = video.recv_from(video_buffer) => (VIDEO, result),
                    result = audio.recv_from(audio_buffer) => (AUDIO, result),
                    () = self.stop_receiving.notified() => return,
                };
                match result {
                    Ok((length, from)) if length > 0 => {
                        self.received[kind].fetch_add(1, Ordering::Relaxed);
                        self.match_ping(kind, from, &buffers[kind][..length]);
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
                        ) => {}
                    Err(e) => error!("Couldn't receive data from udp socket: {e}"),
                    Ok(_) => error!("Couldn't receive data from udp socket: empty datagram"),
                }
            }
        });
    }

    fn match_ping(&self, kind: usize, from: SocketAddr, data: &[u8]) {
        trace!(
            "Recv: {from} :: {}",
            if kind == VIDEO { "VIDEO" } else { "AUDIO" }
        );
        for session in self.sessions.lock().unwrap().iter() {
            if !session.waiting[kind].load(Ordering::Acquire) {
                continue;
            }
            let version = if data.len() >= 20 && data[..16] == session.ping_payload[..] {
                2
            } else if !session.session_id_v1
                && data == b"PING"
                && session.peer_ip.map(|ip| ip.to_canonical()) == Some(from.ip().to_canonical())
            {
                1
            } else {
                continue;
            };
            debug!("Received ping [v{version}] from {from} [{data:02x?}]");
            session.addresses.lock().unwrap().peers[kind] = Some(from);
            session.pinged.notify_all();
        }
    }

    pub fn run_control(&self, handler: &mut dyn Handler) {
        let mut peers: HashMap<usize, Arc<Session>> = HashMap::new();
        let mut draining: Vec<usize> = Vec::new();
        let mut sessions: Vec<Arc<Session>> = Vec::new();
        loop {
            sessions.clear();
            sessions.extend(self.sessions.lock().unwrap().iter().cloned());
            let now = Instant::now();
            for session in &sessions {
                let timed_out = {
                    let mut control = session.control.lock().unwrap();
                    control
                        .received_baseline
                        .get_or_insert(unsafe { (*self.host).total_received_packets });
                    let timed_out = now > control.deadline;
                    if timed_out {
                        control.deadline = now + session.ping_timeout;
                        self.log_ping_timeout(session, &control);
                    }
                    timed_out
                };
                if timed_out {
                    handler.handle(session, Event::Disconnected);
                }
                if !session.control.lock().unwrap().peer.is_null() {
                    session.tick_pacing(now);
                }
                let stop = session.stop.load(Ordering::Acquire);
                if stop != 0 {
                    self.remove_session(session);
                    let peer = session.control.lock().unwrap().peer;
                    if !peer.is_null() {
                        peers.remove(&(peer as usize));
                        // A disconnect that reaches the client in the same receive batch as the
                        // termination makes ENet drop the undispatched termination
                        if stop == 2 {
                            send_termination(session, peer);
                            unsafe {
                                enet_peer_disconnect_later(peer, 0);
                                enet_host_flush(self.host);
                            }
                            draining.push(peer as usize);
                        } else {
                            unsafe { enet_peer_disconnect_now(peer, 0) };
                        }
                        session.control.lock().unwrap().peer = ptr::null_mut();
                    }
                    handler.handle(session, Event::Ended);
                }
            }

            let disconnecting = |&peer: &usize| {
                (ENET_PEER_STATE_DISCONNECT_LATER..=ENET_PEER_STATE_ACKNOWLEDGING_DISCONNECT)
                    .contains(&unsafe { (*(peer as *mut ENetPeer)).state })
            };
            draining.retain(disconnecting);
            let Some(timeout) = handler.tick() else {
                break;
            };
            self.service(handler, &mut peers, timeout);
        }

        sessions.clear();
        sessions.append(&mut self.sessions.lock().unwrap());
        for session in &sessions {
            let peer = session.control.lock().unwrap().peer;
            if !peer.is_null() {
                send_termination(session, peer);
            }
            session.request_stop(false);
            handler.handle(session, Event::Shutdown);
        }
        unsafe { enet_host_flush(self.host) };
        *self.leftover_peers.lock().unwrap() = peers.into_keys().chain(draining).collect();
    }

    fn log_ping_timeout(&self, session: &Session, control: &Control) {
        if control.peer.is_null() {
            info!("{}: Ping Timeout", session.peer_address);
            let received = unsafe { (*self.host).total_received_packets }
                .wrapping_sub(control.received_baseline.unwrap_or_default());
            if received == 0 {
                error!(
                    "The control stream peer never connected and no UDP datagrams reached the control socket (port {}) during this session. Inbound UDP is most likely being blocked before it reaches Sunshine. Check Windows Firewall, VPN clients with kill switches or LAN blocking (e.g. NordVPN, Private Internet Access - these filter traffic even while disconnected), and router/NAT port forwarding.",
                    self.control_port
                );
            } else {
                error!(
                    "The control stream peer never connected, but {received} UDP datagram(s) reached the control socket (port {}). The ENet handshake did not complete; outbound replies to the client may be getting dropped.",
                    self.control_port
                );
            }
        } else {
            let address = to_socket_address(unsafe { &(*control.peer).address });
            info!(
                "{}: Ping Timeout",
                address.map_or_else(String::new, |a| a.ip().to_string())
            );
        }
    }

    fn service(
        &self,
        handler: &mut dyn Handler,
        peers: &mut HashMap<usize, Arc<Session>>,
        timeout: u32,
    ) {
        let mut event: ENetEvent = unsafe { mem::zeroed() };
        if unsafe { enet_host_service(self.host, &mut event, timeout) } <= 0 {
            return;
        }
        let peer = event.peer;
        let session = match peers.get(&(peer as usize)) {
            Some(session) => session.clone(),
            None if event.event_type != ENET_EVENT_TYPE_CONNECT => {
                if event.event_type == ENET_EVENT_TYPE_RECEIVE {
                    unsafe { enet_packet_destroy(event.packet) };
                }
                return;
            }
            None => match self.claim_session(peer, event.data) {
                Some(session) => {
                    peers.insert(peer as usize, session.clone());
                    session
                }
                None => {
                    let address = to_socket_address(unsafe { &(*peer).address });
                    warn!(
                        "Rejected connection from [{}]: it's not properly set up",
                        address.map_or_else(String::new, |a| a.ip().to_string())
                    );
                    unsafe { enet_peer_disconnect_now(peer, 0) };
                    return;
                }
            },
        };
        session.control.lock().unwrap().deadline = Instant::now() + session.ping_timeout;

        match event.event_type {
            ENET_EVENT_TYPE_RECEIVE => {
                // ENet has no data for an empty packet
                let data = match unsafe { &*event.packet } {
                    packet if packet.data.is_null() => &[],
                    packet => unsafe {
                        std::slice::from_raw_parts(packet.data, packet.data_length)
                    },
                };
                session.receive(handler, data);
                unsafe { enet_packet_destroy(event.packet) };
            }
            ENET_EVENT_TYPE_CONNECT => {
                info!("CLIENT CONNECTED");
                if session.peer_timeout_ms > 0 {
                    unsafe {
                        enet_peer_timeout(
                            peer,
                            ENET_PEER_TIMEOUT_LIMIT,
                            session.peer_timeout_ms,
                            session.peer_timeout_ms,
                        )
                    };
                    info!("Control peer timeout set to {} ms", session.peer_timeout_ms);
                }
                let local = to_socket_address(unsafe { &(*peer).local_address }).map(|a| a.ip());
                session.addresses.lock().unwrap().local = local;
                debug!(
                    "Control local address [{}]",
                    local.map_or_else(String::new, |ip| ip.to_string())
                );
                handler.handle(&session, Event::Connected);
            }
            ENET_EVENT_TYPE_DISCONNECT => {
                info!("CLIENT DISCONNECTED");
                handler.handle(&session, Event::Disconnected);
            }
            _ => {}
        }
    }

    fn claim_session(&self, peer: *mut ENetPeer, connect_data: u32) -> Option<Arc<Session>> {
        let address = to_socket_address(unsafe { &(*peer).address })?;
        let sessions = self.sessions.lock().unwrap();
        let session = sessions.iter().find(|session| {
            if !session.control.lock().unwrap().peer.is_null() {
                return false;
            }
            if session.session_id_v1 {
                session.connect_data == connect_data
            } else {
                session.peer_ip.map(|ip| ip.to_canonical()) == Some(address.ip().to_canonical())
            }
        })?;
        debug!(
            "Initialized new control stream session by {}",
            if session.session_id_v1 {
                "connect data match [v2]"
            } else {
                "IP address match [v1]"
            }
        );
        debug!("Control peer address [{address}]");
        session.control.lock().unwrap().peer = peer;
        Some(session.clone())
    }
}

fn send_termination(session: &Session, peer: *mut ENetPeer) {
    let mut plaintext = [0u8; 8];
    plaintext[..2].copy_from_slice(&TERMINATION.to_le_bytes());
    plaintext[2..4].copy_from_slice(&4u16.to_le_bytes());
    plaintext[4..].copy_from_slice(&0x8003_0023u32.to_be_bytes());
    if !session.send_control(&plaintext, false) {
        let address = to_socket_address(unsafe { &(*peer).address });
        warn!(
            "Couldn't send termination code to [{}]",
            address.map_or_else(String::new, |a| a.to_string())
        );
    }
}

impl Session {
    pub fn stream(&self) -> &Arc<Stream> {
        &self.stream
    }

    pub fn owner(&self) -> Option<Arc<session::Session>> {
        self.owner.upgrade()
    }

    pub fn request_stop(&self, graceful: bool) {
        let _ = self.stop.compare_exchange(
            0,
            if graceful { 2 } else { 1 },
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub fn round_trip_time(&self) -> u32 {
        let peer = self.control.lock().unwrap().peer;
        if peer.is_null() {
            0
        } else {
            unsafe { (*peer).round_trip_time }
        }
    }

    pub fn wait_ping(&self, video: bool) -> Option<SocketAddr> {
        let kind = if video { VIDEO } else { AUDIO };
        let baseline = self.stream.received[kind].load(Ordering::Relaxed);
        self.waiting[kind].store(true, Ordering::Release);
        let (addresses, _) = self
            .pinged
            .wait_timeout_while(self.addresses.lock().unwrap(), self.ping_timeout, |a| {
                a.peers[kind].is_none()
            })
            .unwrap();
        self.waiting[kind].store(false, Ordering::Release);
        if let Some(peer) = addresses.peers[kind] {
            return Some(peer);
        }

        error!("Initial Ping Timeout");
        let name = if video { "video" } else { "audio" };
        let received = self.stream.received[kind]
            .load(Ordering::Relaxed)
            .wrapping_sub(baseline);
        if received == 0 {
            error!(
                "No UDP datagrams reached the {name} socket while waiting for the client's ping. Inbound UDP is most likely being blocked before it reaches Sunshine. Check Windows Firewall, VPN clients with kill switches or LAN blocking (e.g. NordVPN, Private Internet Access - these filter traffic even while disconnected), and router/NAT port forwarding."
            );
        } else {
            error!(
                "{received} UDP datagram(s) reached the {name} socket, but none matched this session's ping. The client may be pinging from an unexpected address or with an unexpected payload."
            );
        }
        None
    }

    pub fn send_control(&self, plaintext: &[u8], haptics: bool) -> bool {
        let mut control = self.control.lock().unwrap();
        let control = &mut *control;
        if control.peer.is_null() {
            return false;
        }
        let buffer = &mut control.buffer;
        buffer.clear();
        if self.encrypted {
            let sequence = control.sequence;
            control.sequence = sequence.wrapping_add(1);
            buffer.extend_from_slice(&ENCRYPTED.to_le_bytes());
            buffer.extend_from_slice(&((4 + 16 + plaintext.len()) as u16).to_le_bytes());
            buffer.extend_from_slice(&sequence.to_le_bytes());
            buffer.extend_from_slice(&[0; 16]);
            buffer.extend_from_slice(plaintext);
            let (header, ciphertext) = buffer.split_at_mut(24);
            let tag = if self.control_v2 {
                // NIST SP 800-38D 8.2.1 deterministic IV: the sequence number, then 'H'ost 'C'ontrol
                let mut iv = [0u8; 12];
                iv[..4].copy_from_slice(&sequence.to_le_bytes());
                iv[10] = b'H';
                iv[11] = b'C';
                control
                    .gcm12
                    .encrypt_in_place_detached(&iv.into(), &[], ciphertext)
            } else {
                let mut iv = [0u8; 16];
                iv[0] = sequence as u8;
                control
                    .gcm16
                    .encrypt_in_place_detached(&iv.into(), &[], ciphertext)
            };
            let Ok(tag) = tag else {
                error!("Couldn't encrypt control data");
                return false;
            };
            header[8..].copy_from_slice(&tag);
        } else {
            buffer.extend_from_slice(plaintext);
        }
        unsafe {
            let packet = enet_packet_create(
                buffer.as_ptr().cast(),
                buffer.len(),
                if haptics {
                    0
                } else {
                    ENET_PACKET_FLAG_RELIABLE
                },
            );
            if packet.is_null() {
                return false;
            }
            if enet_peer_send(
                control.peer,
                if haptics { HAPTICS_CHANNEL } else { 0 },
                packet,
            ) != 0
            {
                enet_packet_destroy(packet);
                return false;
            }
        }
        true
    }

    fn receive(&self, handler: &mut dyn Handler, data: &[u8]) {
        let Some(packet_type) = read(data, 0).map(u16::from_le_bytes) else {
            warn!("Ignoring runt control packet ({} bytes)", data.len());
            return;
        };
        if self.encrypted && packet_type != ENCRYPTED {
            error!("Dropping unencrypted message on encrypted control stream: {packet_type:04x}");
            return;
        }
        if packet_type != ENCRYPTED {
            self.dispatch(handler, packet_type, &data[2..]);
            return;
        }

        trace!("type [IDX_ENCRYPTED]");
        let (Some(length), Some(sequence)) = (
            read(data, 2).map(u16::from_le_bytes),
            read(data, 4).map(u32::from_le_bytes),
        ) else {
            warn!("Control: malformed encrypted packet header");
            return;
        };
        if data.len() != length as usize + 4 {
            warn!(
                "Control: malformed encrypted packet length {length} for payload {}",
                data.len()
            );
            return;
        }
        if length < 16 + 4 + 4 {
            warn!("Control: Runt packet");
            return;
        }
        let (tag, ciphertext) = data[8..].split_at(16);

        let mut plaintext = {
            let mut control = self.control.lock().unwrap();
            let mut plaintext = mem::take(&mut control.buffer);
            plaintext.clear();
            plaintext.extend_from_slice(ciphertext);
            let decrypted = if self.control_v2 {
                let mut iv = [0u8; 12];
                iv[..4].copy_from_slice(&sequence.to_le_bytes());
                iv[10] = b'C';
                iv[11] = b'C';
                control
                    .gcm12
                    .decrypt_in_place_detached(&iv.into(), &[], &mut plaintext, tag.into())
            } else {
                let mut iv = [0u8; 16];
                iv[0] = sequence as u8;
                control
                    .gcm16
                    .decrypt_in_place_detached(&iv.into(), &[], &mut plaintext, tag.into())
            };
            if decrypted.is_err() {
                control.buffer = plaintext;
                drop(control);
                error!("Failed to verify tag");
                handler.handle(self, Event::Stop);
                return;
            }
            plaintext
        };

        match read(&plaintext, 0).map(u16::from_le_bytes) {
            Some(_) if plaintext.len() < 4 => {
                warn!("Control: malformed decrypted control packet");
                handler.handle(self, Event::Stop);
            }
            None => {
                warn!("Control: malformed decrypted control packet");
                handler.handle(self, Event::Stop);
            }
            Some(ENCRYPTED) => {
                error!("Bad packet type [IDX_ENCRYPTED] found");
                handler.handle(self, Event::Stop);
            }
            Some(INPUT_DATA) => handler.handle(self, Event::Input(&plaintext[4..])),
            Some(inner) => self.dispatch(handler, inner, &plaintext[4..]),
        }
        plaintext.clear();
        self.control.lock().unwrap().buffer = mem::take(&mut plaintext);
    }

    fn dispatch(&self, handler: &mut dyn Handler, packet_type: u16, payload: &[u8]) {
        let i32_le = |offset| read(payload, offset).map(i32::from_le_bytes);
        let i64_le = |offset| read(payload, offset).map(i64::from_le_bytes);
        match packet_type {
            PERIODIC_PING => {
                trace!("type [IDX_PERIODIC_PING]");
                self.observe_ping(payload);
            }
            FRAME_FEC_STATUS => self.observe_fec_status(payload),
            START_A => debug!("type [IDX_START_A]"),
            START_B => debug!("type [IDX_START_B]"),
            TERMINATION | LEGACY_TERMINATION => {
                debug!("type [IDX_TERMINATION]");
                if let Some(code) = read(payload, 0).map(u32::from_be_bytes) {
                    info!("Client requested termination with reason 0x{code:x}");
                } else if let Some(code) = read(payload, 0).map(u16::from_le_bytes) {
                    info!("Client requested termination with reason 0x{code:x}");
                } else {
                    info!(
                        "Client requested termination with empty reason payload ({} bytes)",
                        payload.len()
                    );
                }
                handler.handle(self, Event::Stop);
            }
            LOSS_STATS => {
                let (Some(count), Some(elapsed_ms), Some(last_good_frame)) =
                    (i32_le(0), i32_le(4), i32_le(12))
                else {
                    warn!(
                        "Ignoring short IDX_LOSS_STATS payload ({} bytes)",
                        payload.len()
                    );
                    return;
                };
                let count = count.clamp(0, 1_000_000);
                trace!(
                    "type [IDX_LOSS_STATS]\n---begin stats---\nloss count since last report [{count}]\ntime in milli since last report [{elapsed_ms}]\nlast good frame [{last_good_frame}]\n---end stats---"
                );
                handler.handle(self, Event::Loss(count.into()));
            }
            REQUEST_IDR_FRAME => {
                debug!("type [IDX_REQUEST_IDR_FRAME]");
                handler.handle(self, Event::RequestIdr);
            }
            INVALIDATE_REF_FRAMES => {
                let (Some(first), Some(last)) = (i64_le(0), i64_le(8)) else {
                    warn!(
                        "Ignoring short IDX_INVALIDATE_REF_FRAMES payload ({} bytes)",
                        payload.len()
                    );
                    return;
                };
                if first < 0 || last < 0 || last < first {
                    warn!(
                        "Ignoring invalid IDX_INVALIDATE_REF_FRAMES payload first={first} last={last}"
                    );
                    return;
                }
                debug!(
                    "type [IDX_INVALIDATE_REF_FRAMES]\nfirstFrame [{first}]\nlastFrame [{last}]"
                );
                handler.handle(self, Event::InvalidateRefFrames(first, last));
            }
            INPUT_DATA => {
                debug!("type [IDX_INPUT_DATA]");
                self.decrypt_legacy_input(handler, payload);
            }
            _ => debug!(
                "type [Unknown] {{ {packet_type:04x} }}\n---data---\n{payload:02x?}\n---end data---"
            ),
        }
    }

    fn decrypt_legacy_input(&self, handler: &mut dyn Handler, payload: &[u8]) {
        let tagged = read(payload, 0)
            .map(i32::from_be_bytes)
            .and_then(|length| usize::try_from(length).ok())
            .and_then(|length| payload.get(4..4 + length));
        let Some(tagged) = tagged.filter(|tagged| tagged.len() >= 16) else {
            warn!(
                "Ignoring malformed IDX_INPUT_DATA payload ({} bytes)",
                payload.len()
            );
            handler.handle(self, Event::Stop);
            return;
        };
        let (tag, ciphertext) = tagged.split_at(16);
        let mut control = self.control.lock().unwrap();
        let mut plaintext = ciphertext.to_vec();
        let iv = control.legacy_input_iv;
        if control
            .gcm16
            .decrypt_in_place_detached(&iv.into(), &[], &mut plaintext, tag.into())
            .is_err()
        {
            drop(control);
            error!("Failed to verify tag");
            handler.handle(self, Event::Stop);
            return;
        }
        if tagged.len() >= 16 + iv.len() {
            control
                .legacy_input_iv
                .copy_from_slice(&payload[payload.len() - 16..]);
        }
        drop(control);
        handler.handle(self, Event::Input(&plaintext));
    }

    pub fn send_audio(&self, data: &[u8]) -> bool {
        let addresses = self.addresses.lock().unwrap();
        let (Some(peer), local) = (addresses.peers[AUDIO], addresses.local) else {
            return true;
        };
        drop(addresses);
        let peer = SockAddr::from(peer);
        let mut audio = self.audio.lock().unwrap();
        let audio = &mut *audio;
        let sequence = audio.sequence;
        let timestamp = audio.timestamp;
        let index = sequence as usize % AUDIO_DATA_SHARDS;
        let shard = &mut audio.shards[index];

        let length = if self.audio_encrypted {
            let mut iv = [0u8; 16];
            iv[..4].copy_from_slice(
                &audio
                    .avri_key_id
                    .wrapping_add(sequence.into())
                    .to_be_bytes(),
            );
            match cbc::Encryptor::<Aes128>::new(&self.key.into(), &iv.into())
                .encrypt_padded_b2b_mut::<Pkcs7>(data, shard)
            {
                Ok(ciphertext) => ciphertext.len(),
                Err(_) => return false,
            }
        } else {
            let Some(target) = shard.get_mut(..data.len()) else {
                return false;
            };
            target.copy_from_slice(data);
            data.len()
        };
        trace!("Audio [seq {sequence}, pts {timestamp}] ::  send...");

        let mut header = [0u8; 12];
        header[0] = 0x80;
        header[1] = 97;
        header[2..4].copy_from_slice(&sequence.to_be_bytes());
        header[4..8].copy_from_slice(&timestamp.to_be_bytes());
        audio.sequence = sequence.wrapping_add(1);
        audio.timestamp = timestamp.wrapping_add(audio.packet_duration);

        let socket = &self.stream.sockets[AUDIO];
        send_from(
            socket,
            &peer,
            local,
            &header,
            &audio.shards[index][..length],
        );

        if index == 0 {
            audio.base_sequence = sequence;
            audio.base_timestamp = timestamp;
        }
        if index == AUDIO_DATA_SHARDS - 1 {
            let mut shards = audio.shards.each_mut().map(|shard| shard.as_mut_ptr());
            unsafe {
                reed_solomon_encode_fn.unwrap()(
                    audio.rs,
                    shards.as_mut_ptr(),
                    shards.len() as c_int,
                    length as c_int,
                )
            };
            for x in 0..AUDIO_FEC_SHARDS {
                let mut header = [0u8; 24];
                header[0] = 0x80;
                header[1] = 127;
                header[2..4].copy_from_slice(&sequence.wrapping_add(x as u16 + 1).to_be_bytes());
                header[12] = x as u8;
                header[13] = 97;
                header[14..16].copy_from_slice(&audio.base_sequence.to_be_bytes());
                header[16..20].copy_from_slice(&audio.base_timestamp.to_be_bytes());
                send_from(
                    socket,
                    &peer,
                    local,
                    &header,
                    &audio.shards[AUDIO_DATA_SHARDS + x][..length],
                );
                trace!(
                    "Audio FEC [{} {x}] ::  send...",
                    sequence & !(AUDIO_DATA_SHARDS as u16 - 1)
                );
            }
        }
        true
    }
}

#[repr(C, align(8))]
struct ControlBuffer([u8; 64]);

#[cfg(unix)]
fn push_control<T>(
    control: &mut ControlBuffer,
    offset: usize,
    level: c_int,
    kind: c_int,
    data: T,
) -> usize {
    unsafe {
        let cmsg = control.0.as_mut_ptr().add(offset).cast::<libc::cmsghdr>();
        let mut header: libc::cmsghdr = mem::zeroed();
        header.cmsg_len = libc::CMSG_LEN(mem::size_of::<T>() as _) as _;
        header.cmsg_level = level;
        header.cmsg_type = kind;
        ptr::write_unaligned(cmsg, header);
        ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast(), data);
        offset + libc::CMSG_SPACE(mem::size_of::<T>() as _) as usize
    }
}

#[cfg(windows)]
fn push_control<T>(
    control: &mut ControlBuffer,
    offset: usize,
    level: i32,
    kind: i32,
    data: T,
) -> usize {
    use windows::Win32::Networking::WinSock::CMSGHDR;
    let header = mem::size_of::<CMSGHDR>().next_multiple_of(mem::align_of::<usize>());
    let cmsg = CMSGHDR {
        cmsg_len: header + mem::size_of::<T>(),
        cmsg_level: level,
        cmsg_type: kind,
    };
    unsafe {
        let start = control.0.as_mut_ptr().add(offset);
        ptr::write_unaligned(start.cast(), cmsg);
        ptr::write_unaligned(start.add(header).cast(), data);
    }
    offset + header + mem::size_of::<T>().next_multiple_of(mem::align_of::<usize>())
}

#[cfg(unix)]
fn write_control(
    control: &mut ControlBuffer,
    source: Option<IpAddr>,
    segment: Option<u16>,
) -> usize {
    let length = match source {
        Some(IpAddr::V4(ip)) => {
            let mut info: libc::in_pktinfo = unsafe { mem::zeroed() };
            info.ipi_spec_dst.s_addr = u32::from_ne_bytes(ip.octets());
            push_control(control, 0, libc::IPPROTO_IP, libc::IP_PKTINFO, info)
        }
        Some(IpAddr::V6(ip)) => {
            let mut info: libc::in6_pktinfo = unsafe { mem::zeroed() };
            info.ipi6_addr.s6_addr = ip.octets();
            push_control(control, 0, libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, info)
        }
        None => 0,
    };
    #[cfg(target_os = "linux")]
    if let Some(size) = segment {
        return push_control(control, length, libc::SOL_UDP, libc::UDP_SEGMENT, size);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = segment;
    length
}

#[cfg(windows)]
fn write_control(
    control: &mut ControlBuffer,
    source: Option<IpAddr>,
    segment: Option<u16>,
) -> usize {
    use windows::Win32::Networking::WinSock::{
        IN_PKTINFO, IN6_PKTINFO, IP_PKTINFO, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_UDP, IPV6_PKTINFO,
        UDP_SEND_MSG_SIZE,
    };
    let length = match source {
        Some(IpAddr::V4(ip)) => {
            let mut info: IN_PKTINFO = unsafe { mem::zeroed() };
            info.ipi_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());
            push_control(control, 0, IPPROTO_IP.0, IP_PKTINFO, info)
        }
        Some(IpAddr::V6(ip)) => {
            let mut info: IN6_PKTINFO = unsafe { mem::zeroed() };
            info.ipi6_addr.u.Byte = ip.octets();
            push_control(control, 0, IPPROTO_IPV6.0, IPV6_PKTINFO, info)
        }
        None => 0,
    };
    match segment {
        Some(size) => push_control(
            control,
            length,
            IPPROTO_UDP.0,
            UDP_SEND_MSG_SIZE,
            u32::from(size),
        ),
        None => length,
    }
}

fn create_message<'a>(
    to: &'a SockAddr,
    buffers: &'a [IoSlice<'a>],
    control: &'a [u8],
) -> MsgHdr<'a, 'a, 'a> {
    let message = MsgHdr::new().with_addr(to).with_buffers(buffers);
    // WSASendMsg fails with WSAEFAULT on an empty control buffer that isn't null
    if control.is_empty() {
        message
    } else {
        message.with_control(control)
    }
}

fn send_from(
    socket: &Socket,
    to: &SockAddr,
    source: Option<IpAddr>,
    header: &[u8],
    payload: &[u8],
) {
    let buffers = [IoSlice::new(header), IoSlice::new(payload)];
    let mut control = ControlBuffer([0; 64]);
    let length = write_control(&mut control, source, None);
    let message = create_message(to, &buffers, &control.0[..length]);
    #[cfg(unix)]
    const ENOBUFS: i32 = libc::ENOBUFS;
    #[cfg(windows)]
    const ENOBUFS: i32 = windows::Win32::Networking::WinSock::WSAENOBUFS.0;
    let deadline = Instant::now() + Duration::from_millis(2);
    loop {
        match socket.sendmsg(&message, 0) {
            Err(e)
                if (e.kind() == io::ErrorKind::WouldBlock || e.raw_os_error() == Some(ENOBUFS))
                    && Instant::now() < deadline =>
            {
                thread::yield_now();
            }
            Err(e) => {
                debug!("Couldn't send to {:?}: {e}", to.as_socket());
                return;
            }
            Ok(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_audio_parity_that_clients_can_decode() {
        init();
        let rs = create_audio_fec();
        let mut shards = [[0u8; 1000]; AUDIO_DATA_SHARDS + AUDIO_FEC_SHARDS];
        for (index, shard) in shards[..AUDIO_DATA_SHARDS].iter_mut().enumerate() {
            shard.iter_mut().skip(index).step_by(4).for_each(|x| *x = 1);
        }
        let mut pointers = shards.each_mut().map(|shard| shard.as_mut_ptr());
        let result = unsafe {
            reed_solomon_encode_fn.unwrap()(
                rs,
                pointers.as_mut_ptr(),
                pointers.len() as c_int,
                1000,
            )
        };
        unsafe { reed_solomon_release_fn.unwrap()(rs) };
        assert_eq!(result, 0);
        let [.., first, second] = shards;
        assert!(first.chunks(4).all(|x| x == [0x77, 0x40, 0x38, 0x0e]));
        assert!(second.chunks(4).all(|x| x == [0xc7, 0xa7, 0x0d, 0x6c]));
    }
}
