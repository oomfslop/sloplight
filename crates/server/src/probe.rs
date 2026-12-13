//! The PyroWave UDP probe: a paced burst of datagrams the client counts

use std::ffi::c_void;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use log::{info, warn};
use serde_json::{Map, Value};
use socket2::{Domain, Protocol, Socket, Type};

use crate::http::{Callback, HttpRequest, RawHeader, RawRequest};
use crate::nvhttp::{self, get_identity, platform, put_status};

const DURATION_MS: u32 = 2000;

#[cfg(windows)]
const ENOBUFS: i32 = 10055;
#[cfg(not(windows))]
const ENOBUFS: i32 = libc::ENOBUFS;
#[cfg(windows)]
const EMSGSIZE: i32 = 10040;
#[cfg(not(windows))]
const EMSGSIZE: i32 = libc::EMSGSIZE;

#[derive(Default)]
struct Outcome {
    expected: u32,
    sent: u32,
    elapsed_ms: f64,
    /// Sends refused for a full buffer and retried, and the last refusal's error
    send_retries: u32,
    last_send_error: i32,
}

fn wait_until(due: Instant) {
    let now = Instant::now();
    if due > now {
        thread::sleep(due - now);
    }
}

/// Sends a token-tagged, numbered datagram stream at `kbps` for two seconds. With `announce`
/// it first trades the token with the client, so the client's observed port is used. A
/// nonzero `fps` sends the packets as video frames, `pace_bps` worth per millisecond.
#[allow(clippy::too_many_arguments)]
fn send_datagrams(
    local: IpAddr,
    peer: SocketAddr,
    kbps: u32,
    packet_size: usize,
    token: &str,
    announce: Option<&mut dyn FnMut(u16)>,
    fps: u32,
    pace_bps: u64,
) -> io::Result<Outcome> {
    let socket = Socket::new(Domain::for_address(peer), Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SocketAddr::new(local, 0).into())?;
    socket.set_nonblocking(true)?;
    let _ = socket.set_send_buffer_size(4 << 20);
    let socket: UdpSocket = socket.into();
    let mut destination = peer;
    if let Some(announce) = announce {
        // Outbound state on the host too: never measured, and may be dropped until the
        // client sends its token
        let _ = socket.send_to(token.as_bytes(), peer);
        announce(socket.local_addr()?.port());
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut next_warmup = Instant::now() + Duration::from_millis(100);
        let mut confirmed = false;
        while Instant::now() < deadline {
            let mut hello = [0u8; 64];
            match socket.recv_from(&mut hello) {
                Ok((length, source))
                    if hello[..length] == *token.as_bytes()
                        && source.ip() == peer.ip()
                        && source.port() >= 1024 =>
                {
                    destination = source;
                    confirmed = true;
                    break;
                }
                Ok(_) => {}
                Err(e)
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionReset
                    ) && e.raw_os_error() != Some(EMSGSIZE) =>
                {
                    return Err(e);
                }
                Err(_) => {}
            }
            let now = Instant::now();
            if now >= next_warmup {
                let _ = socket.send_to(token.as_bytes(), peer);
                next_warmup = now + Duration::from_millis(100);
            }
            wait_until(deadline.min(now + Duration::from_millis(1)));
        }
        if !confirmed {
            return Err(io::Error::other(
                "The client did not complete the UDP handshake",
            ));
        }
    }
    // The streaming budget's worst-case wire charge: packet, RTP, encryption, UDP, IPv6 and
    // Ethernet preamble, gap and FCS
    let wire_bytes = packet_size as u64 + 134;
    let expected = u64::from(kbps) * u64::from(DURATION_MS) / (8 * wire_bytes);
    let mut sender = Sender {
        socket,
        destination,
        packet: vec![0x5a; packet_size + 48],
        sequence: 0,
        outcome: Outcome {
            expected: expected as u32,
            ..Outcome::default()
        },
    };
    sender.packet[..token.len()].copy_from_slice(token.as_bytes());
    let expected = u64::from(sender.outcome.expected);
    let start = Instant::now();
    // Bounds an overload rather than queueing an arbitrarily long send
    let overloaded = || start.elapsed() > Duration::from_millis(u64::from(DURATION_MS) + 100);
    if fps > 0 {
        let frames = (u64::from(fps) * u64::from(DURATION_MS) / 1000).max(1);
        let ip_header = if destination.is_ipv6() { 40 } else { 20 };
        let wire_bytes = sender.packet.len() as u64 + 8 + ip_header + 38;
        let group = ((pace_bps / 8 / 1000 / wire_bytes) as u32).max(1);
        for frame in 0..frames {
            if overloaded() {
                break;
            }
            let frame_start =
                start + Duration::from_nanos(u64::from(DURATION_MS) * 1_000_000 * frame / frames);
            let frame_end = (expected * (frame + 1) / frames) as u32;
            let mut quantum = 0;
            while sender.sequence < frame_end && !overloaded() {
                wait_until(frame_start + Duration::from_millis(quantum));
                sender.send_until(frame_end.min(sender.sequence + group));
                quantum += 1;
            }
        }
    } else {
        for tick in 0..u64::from(DURATION_MS) {
            wait_until(start + Duration::from_millis(tick));
            sender.send_until((expected * (tick + 1) / u64::from(DURATION_MS)) as u32);
            if overloaded() {
                break;
            }
        }
    }
    let mut outcome = sender.outcome;
    let deadline = start + Duration::from_millis(u64::from(DURATION_MS));
    while Instant::now() < deadline {
        wait_until(deadline);
    }
    outcome.elapsed_ms = start.elapsed().as_nanos() as f64 / 1e6;
    Ok(outcome)
}

struct Sender {
    socket: UdpSocket,
    destination: SocketAddr,
    packet: Vec<u8>,
    sequence: u32,
    outcome: Outcome,
}

impl Sender {
    fn send_until(&mut self, end: u32) {
        while self.sequence < end {
            self.packet[32..36].copy_from_slice(&self.sequence.to_be_bytes());
            // A full send buffer (a NIC stall, a link pause) is retried a while, as the stream
            // sender does
            let retry_until = Instant::now() + Duration::from_micros(1000);
            let mut retried = false;
            loop {
                let error = match self.socket.send_to(&self.packet, self.destination) {
                    Ok(length) if length == self.packet.len() => {
                        self.outcome.sent += 1;
                        break;
                    }
                    Ok(_) => break,
                    Err(e) => e,
                };
                self.outcome.last_send_error = error.raw_os_error().unwrap_or(0);
                let full = error.kind() == io::ErrorKind::WouldBlock
                    || error.raw_os_error() == Some(ENOBUFS);
                if !full || Instant::now() >= retry_until {
                    break;
                }
                if !retried {
                    retried = true;
                    self.outcome.send_retries += 1;
                }
                thread::yield_now();
            }
            self.sequence += 1;
        }
    }
}

/// `printf("%.*g")`
fn format_g(value: f64, precision: usize) -> String {
    let scientific = format!("{:.*e}", precision - 1, value);
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let trim = |text: &str| {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text.to_owned()
        }
    };
    if exponent < -4 || exponent >= precision as i32 {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.unsigned_abs())
    } else {
        let decimals = (precision as i32 - 1 - exponent) as usize;
        trim(&format!("{value:.decimals$}"))
    }
}

/// Runs `run` holding the stream lifecycle gate unless streams are active, returning whether it ran
pub fn run_idle<F: FnOnce()>(probe: bool, run: F) -> bool {
    unsafe extern "C" fn call<F: FnOnce()>(context: *mut c_void) {
        if let Some(run) = unsafe { &mut *context.cast::<Option<F>>() }.take() {
            run();
        }
    }
    let mut run = Some(run);
    unsafe { (platform().run_idle)(probe, (&raw mut run).cast(), call::<F>) }
}

/// Answers the probe's figures, or with `handshake=1` its headers first: their port is the one
/// the client sends its token to
pub fn send_udp_probe(info: &RawRequest, mut request: Box<HttpRequest>) {
    if get_identity(info).is_none() {
        return request.respond(403, &[], b"Paired client required");
    }
    let ran = run_idle(true, || probe(info, &mut request));
    if !ran {
        request.respond(400, &[], b"Stop streaming before testing bandwidth");
    }
}

fn probe(info: &RawRequest, request: &mut HttpRequest) {
    let get = |name| info.get_query(name).unwrap_or_default();
    let parse = |name| {
        let value = get(name);
        if value.is_empty() || value.len() > 7 || !value.iter().all(u8::is_ascii_digit) {
            return 0;
        }
        std::str::from_utf8(value).unwrap().parse::<u32>().unwrap()
    };
    let (kbps, port, packet_size) = (parse("kbps"), parse("port"), parse("packetsize"));
    let token = get("token");
    let handshake = info.get_query("handshake").unwrap_or(b"0");
    // A frame-shaped schedule needs both, and its pace carries at least the average rate
    let burst = !get("fps").is_empty() || !get("pacekbps").is_empty();
    let (fps, pace_kbps) = if burst {
        (parse("fps"), parse("pacekbps"))
    } else {
        (0, 0)
    };
    if !(5000..=3000000).contains(&kbps)
        || !(1024..=65535).contains(&port)
        || !(256..=1392).contains(&packet_size)
        || token.len() != 32
        || !token.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        || !matches!(handshake, b"0" | b"1")
        || (burst && (!(10..=500).contains(&fps) || pace_kbps < kbps || pace_kbps > 9999999))
    {
        return request.respond(400, &[], b"Invalid UDP probe parameters");
    }
    let token = std::str::from_utf8(token).unwrap();
    let mut announced = false;
    let mut announce = |udp_port: u16| {
        // Close framing leaves the XML unfinished until the handshake and the transfer are done
        let udp_port = udp_port.to_string();
        let headers = [
            ("Content-Type", "application/xml"),
            ("Cache-Control", "no-store"),
            ("Connection", "close"),
            ("X-PyroWave-Udp-Port", udp_port.as_str()),
        ]
        .map(|(name, value)| RawHeader {
            name: name.into(),
            value: value.into(),
        });
        request.write(
            200,
            &headers,
            true,
            b"",
            false,
            Callback::new(std::ptr::null_mut(), None),
        );
        announced = true;
    };
    let addresses = info
        .get_local_address()
        .parse::<IpAddr>()
        .and_then(|local| Ok((local, info.get_peer_address().parse::<IpAddr>()?)));
    let outcome = addresses
        .map_err(io::Error::other)
        .and_then(|(local, peer)| {
            send_datagrams(
                local,
                SocketAddr::new(peer, port as u16),
                kbps,
                packet_size as usize,
                token,
                (handshake == b"1").then_some(&mut announce as &mut dyn FnMut(u16)),
                fps,
                u64::from(pace_kbps) * 1000,
            )
        });
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(e) => {
            warn!("PyroWave UDP probe failed: {e}");
            if !announced {
                return request.respond(500, &[], b"UDP probe failed");
            }
            let mut root = Map::new();
            put_status(&mut root, 500, Some(&e.to_string()));
            return write_body(request, root);
        }
    };
    let mut root = Map::new();
    put_status(&mut root, 200, None);
    root.insert("expected".into(), outcome.expected.into());
    root.insert("sent".into(), outcome.sent.into());
    root.insert("elapsedMs".into(), format_g(outcome.elapsed_ms, 17).into());
    root.insert("sendRetries".into(), outcome.send_retries.into());
    root.insert("lastSendError".into(), outcome.last_send_error.into());
    let burst = if fps > 0 {
        format!(" as {fps} FPS frames paced at {pace_kbps} kbps")
    } else {
        String::new()
    };
    let error = if outcome.last_send_error != 0 {
        format!(", last send error {}", outcome.last_send_error)
    } else {
        String::new()
    };
    info!(
        "PyroWave UDP probe: {kbps} kbps{burst}, sent {}/{} in {} ms, {} packets retried after a full send buffer{error}",
        outcome.sent,
        outcome.expected,
        format_g(outcome.elapsed_ms, 6),
        outcome.send_retries
    );
    if announced {
        write_body(request, root);
    } else {
        nvhttp::send_xml(request, root, false);
    }
}

fn write_body(request: &mut HttpRequest, root: Map<String, Value>) {
    let tree = Map::from_iter([("root".to_owned(), Value::Object(root))]);
    let body = nvhttp::render_xml(&tree);
    let sent = Callback::new(std::ptr::null_mut(), None);
    request.write(200, &[], true, body.as_bytes(), true, sent);
}
