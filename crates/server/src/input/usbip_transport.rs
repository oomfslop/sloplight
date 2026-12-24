// SPDX-License-Identifier: GPL-3.0-or-later

//! Attaches a DualSense to Windows with the usbip-win2 driver, from a loopback USB/IP server

use std::ffi::c_void;
use std::io::{ErrorKind, Read, Write};
use std::mem;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::windows::io::{AsRawSocket, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{ptr, slice};

use socket2::{Domain, Protocol, Socket, Type};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DEVNODE_STATUS_FLAGS, CM_DRP_ADDRESS, CM_DRP_CLASS, CM_Get_Child, CM_Get_DevNode_PropertyW,
    CM_Get_DevNode_Registry_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_IDW,
    CM_Get_Device_Interface_PropertyW, CM_Get_Sibling, CM_LOCATE_DEVNODE_NORMAL,
    CM_Locate_DevNodeW, CM_PROB, CR_SUCCESS, DN_STARTED,
};
use windows::Win32::Devices::Properties::{DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING, DEVPROPTYPE};
use windows::Win32::Foundation::{
    DEVPROPKEY, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER,
    ERROR_IO_PENDING, ERROR_TIMEOUT, GENERIC_READ, GENERIC_WRITE, PROPERTYKEY, RPC_E_CHANGED_MODE,
    WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
};
use windows::Win32::Networking::WinSock::{
    POLLRDNORM, POLLWRNORM, SO_EXCLUSIVEADDRUSE, SOCKET, SOL_SOCKET, WSAPOLLFD, WSAPoll, setsockopt,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::System::Variant::VT_CLSID;
use windows::core::{GUID, HSTRING, PCWSTR, Result as WindowsResult};

use super::device::{
    FILE_DEVICE_UNKNOWN, READ_ACCESS, WRITE_ACCESS, get_error_code, list_interfaces,
    make_control_code,
};
use super::usbip::Slot;
use super::usbip_session::{Event, Session, get_bus_id};
use crate::win::{borrow, own};

/*
 * Public IOCTL declarations adapted from usbip-win2 v.0.9.8.1,
 * include/usbip/vhci.h, include/usbip/consts.h and include/usbip/ch9.h.
 * Source: https://github.com/vadimgrn/usbip-win2/tree/55e1fa7f0c2157017b02dc1f3236e98169a535e4
 * Only the unmodified signed driver's user-mode ABI is used.
 *
 * BSD 2-Clause License
 *
 * Copyright (c) 2021-2026, Vadym Hrynchyshyn <vadimgrn@gmail.com>
 *
 * Redistribution and use in source and binary forms, with or without
 * modification, are permitted provided that the following conditions are met:
 *
 * 1. Redistributions of source code must retain the above copyright notice,
 *    this list of conditions and the following disclaimer.
 *
 * 2. Redistributions in binary form must reproduce the above copyright notice,
 *    this list of conditions and the following disclaimer in the documentation
 *    and/or other materials provided with the distribution.
 *
 * THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
 * AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
 * IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
 * ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE
 * LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
 * CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
 * SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
 * INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
 * CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
 * ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
 * POSSIBILITY OF SUCH DAMAGE.
 */

const ATTACH_ONCE: u32 = 0x806;
const DETACH: u32 = 0x801;
const LIST_DEVICES: u32 = 0x802;
const CANCEL_ATTACH: u32 = 0x805;

#[repr(C)]
#[derive(Clone, Copy)]
struct Location {
    port: i32,
    hash: u32,
    bus_id: [u8; 32],
    service: [u8; 32],
    host: [u8; 1025],
    padding: [u8; 3],
}

#[repr(C)]
struct AttachRequest {
    size: u32,
    location: Location,
    serial: [u8; 16],
    socket_events: [u8; 4],
}

#[repr(C)]
struct CancelRequest {
    size: u32,
    location: Location,
    count: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImportedDevice {
    location: Location,
    device_id: u32,
    speed: i32,
    vendor: u16,
    product: u16,
    serial: [u8; 16],
    serial_index: u8,
    socket_events: u8,
}

const _: () = {
    assert!(size_of::<Location>() == 1100);
    assert!(size_of::<AttachRequest>() == 1124);
    assert!(size_of::<CancelRequest>() == 1108);
    assert!(size_of::<ImportedDevice>() == 1132);
};

/// Detaching addresses a port number, which the driver reuses. Keeps our controllers from taking
/// a port between finding its owner and detaching it.
static LIFECYCLE: Mutex<()> = Mutex::new(());

const LOCALHOST: &str = "127.0.0.1";

struct Request {
    device: OwnedHandle,
    event: OwnedHandle,
    overlapped: OVERLAPPED,
    input: Vec<u8>,
    output: Vec<u8>,
}

// The kernel's references are to the heap
unsafe impl Send for Request {}

impl Request {
    fn finish(mut self: Box<Self>) -> Result<Vec<u8>, u32> {
        let mut size = 0;
        unsafe { GetOverlappedResult(borrow(&self.device), &self.overlapped, &mut size, false) }
            .map_err(|e| get_error_code(&e))?;
        if size as usize > self.output.len() {
            return Err(ERROR_INVALID_DATA.0);
        }
        self.output.truncate(size as usize);
        Ok(mem::take(&mut self.output))
    }

    fn wait(&self, timeout_ms: u32) -> bool {
        (unsafe { WaitForSingleObject(borrow(&self.event), timeout_ms) }) == WAIT_OBJECT_0
    }
}

type LateCompletion = Box<dyn FnOnce(Result<Vec<u8>, u32>) + Send>;

/// Fails with ERROR_TIMEOUT when the driver takes too long, and then calls `late` with the actual
/// result. The request is canceled at the timeout unless told otherwise.
fn control(
    device: &OwnedHandle,
    function: u32,
    input: Vec<u8>,
    output_size: usize,
    timeout_ms: u32,
    cancel: bool,
    late: Option<LateCompletion>,
) -> Result<Vec<u8>, u32> {
    let to_code = |e: &windows::core::Error| get_error_code(e);
    let event = own(unsafe { CreateEventW(None, true, false, None) }.map_err(|e| to_code(&e))?);
    // Shared with the kernel until the request completes
    let request = Box::into_raw(Box::new(Request {
        device: device
            .try_clone()
            .map_err(|e| e.raw_os_error().unwrap_or_default() as u32)?,
        overlapped: OVERLAPPED {
            hEvent: borrow(&event),
            ..Default::default()
        },
        event,
        input,
        output: vec![0; output_size],
    }));
    let started = unsafe {
        DeviceIoControl(
            borrow(&(*request).device),
            make_control_code(FILE_DEVICE_UNKNOWN, function, READ_ACCESS | WRITE_ACCESS),
            Some((*request).input.as_ptr().cast()),
            (*request).input.len() as u32,
            Some((*request).output.as_mut_ptr().cast()),
            output_size as u32,
            None,
            Some(&raw mut (*request).overlapped),
        )
    };
    let started = started.map_err(|e| to_code(&e));
    if let Err(e) = started
        && e != ERROR_IO_PENDING.0
    {
        drop(unsafe { Box::from_raw(request) });
        return Err(e);
    }
    let is_done = |timeout_ms| unsafe { (*request).wait(timeout_ms) };
    if is_done(timeout_ms) {
        return unsafe { Box::from_raw(request) }.finish();
    }
    if cancel {
        let _ = unsafe {
            CancelIoEx(
                borrow(&(*request).device),
                Some(&raw const (*request).overlapped),
            )
        };
    }
    if cancel && is_done(2000) {
        let result = unsafe { Box::from_raw(request) }.finish();
        if let Some(late) = late {
            late(result);
        }
    } else {
        struct Pending(*mut Request);
        unsafe impl Send for Pending {}
        let pending = Pending(request);
        thread::spawn(move || {
            let Pending(request) = { pending };
            unsafe { (*request).wait(INFINITE) };
            let result = unsafe { Box::from_raw(request) }.finish();
            if let Some(late) = late {
                late(result);
            }
        });
    }
    Err(ERROR_TIMEOUT.0)
}

fn to_bytes<T>(request: &T) -> Vec<u8> {
    unsafe { slice::from_raw_parts(ptr::from_ref(request).cast(), size_of::<T>()) }.to_vec()
}

/// The text with NULs behind it, which has to be shorter than the field
fn to_field<const N: usize>(text: &str) -> [u8; N] {
    let mut field = [0; N];
    field[..text.len()].copy_from_slice(text.as_bytes());
    field
}

fn make_location(service: &str, bus_id: &str) -> Location {
    Location {
        port: 0,
        hash: 0,
        bus_id: to_field(bus_id),
        service: to_field(service),
        host: to_field(LOCALHOST),
        padding: [0; 3],
    }
}

fn list_devices(device: &OwnedHandle, capacity: usize) -> Result<Vec<ImportedDevice>, u32> {
    // The driver only checks the size that it was compiled with
    let input = (4 + size_of::<ImportedDevice>() as u32)
        .to_le_bytes()
        .to_vec();
    let size = 4 + capacity * size_of::<ImportedDevice>();
    let output = control(device, LIST_DEVICES, input, size, 1000, true, None)?;
    let devices = output.get(4..).ok_or(ERROR_INVALID_DATA.0)?;
    if !devices.len().is_multiple_of(size_of::<ImportedDevice>()) {
        return Err(ERROR_INVALID_DATA.0);
    }
    Ok(devices
        .chunks_exact(size_of::<ImportedDevice>())
        .map(|bytes| unsafe { ptr::read_unaligned(bytes.as_ptr().cast()) })
        .collect())
}

fn cancel_attach(device: &OwnedHandle, service: &str, bus_id: &str) {
    let request = to_bytes(&CancelRequest {
        size: size_of::<CancelRequest>() as u32,
        location: make_location(service, bus_id),
        count: 0,
    });
    let _ = control(
        device,
        CANCEL_ATTACH,
        request,
        size_of::<CancelRequest>(),
        1000,
        true,
        None,
    );
}

fn make_detach_request(port: i32) -> Vec<u8> {
    [8u32.to_le_bytes(), port.to_le_bytes()].concat()
}

/// The driver and the device node of its virtual host controller
fn open_driver() -> Option<(OwnedHandle, u32)> {
    list_interfaces(&GUID::from_u128(0xB4030C06_DC5F_4FCC_87EB_E5515A0935C0))
        .into_iter()
        .find_map(|path| {
            let device = unsafe {
                CreateFileW(
                    &path,
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            Some((own(device.ok()?), find_node(&path)?))
        })
}

fn find_node(path: &HSTRING) -> Option<u32> {
    let instance_id = DEVPROPKEY {
        fmtid: GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57),
        pid: 256,
    };
    let mut instance = [0u16; 200];
    let mut size = size_of_val(&instance) as u32;
    let mut kind = DEVPROPTYPE::default();
    let mut node = 0;
    let found = unsafe {
        CM_Get_Device_Interface_PropertyW(
            path,
            &instance_id,
            &mut kind,
            Some(instance.as_mut_ptr().cast()),
            &mut size,
            0,
        )
    } == CR_SUCCESS
        && kind == DEVPROP_TYPE_STRING
        && unsafe {
            CM_Locate_DevNodeW(
                &mut node,
                PCWSTR(instance.as_ptr()),
                CM_LOCATE_DEVNODE_NORMAL,
            )
        } == CR_SUCCESS;
    found.then_some(node)
}

pub fn is_available() -> bool {
    open_driver().is_some_and(|(device, _)| list_devices(&device, 255).is_ok())
}

/// What the server's thread works with
struct Link {
    listener: TcpListener,
    slot: Weak<Slot>,
    report: Mutex<[u8; 64]>,
    stopping: AtomicBool,
    imported: AtomicBool,
}

struct Attachment {
    device: OwnedHandle,
    host_node: u32,
    link: Option<Arc<Link>>,
    server: Option<JoinHandle<()>>,
    service: String,
    bus_id: String,
    serial: String,
    port: AtomicI32,
}

/// An attached DualSense. Its callbacks run on the server's thread and must not drop it.
pub struct Controller(Arc<Attachment>);

impl Controller {
    pub fn attach(slot_number: u8, slot: Weak<Slot>, report: [u8; 64]) -> Option<Controller> {
        let (device, host_node) = open_driver()?;
        list_devices(&device, 255).ok()?;
        let listener = listen().ok()?;
        let service = listener.local_addr().ok()?.port().to_string();
        let link = Arc::new(Link {
            listener,
            slot,
            report: Mutex::new(report),
            stopping: AtomicBool::new(false),
            imported: AtomicBool::new(false),
        });
        let server = thread::spawn({
            let link = link.clone();
            move || {
                link.serve(slot_number);
                link.imported.store(false, Ordering::Release);
            }
        });
        let random = rand::random::<u64>() & 0xFFFF_FFFF_FFFF;
        let attachment = Arc::new(Attachment {
            device,
            host_node,
            link: Some(link),
            server: Some(server),
            service,
            bus_id: get_bus_id(slot_number),
            serial: format!("VS{random:012X}{slot_number:X}"),
            port: AtomicI32::new(0),
        });

        let request = to_bytes(&AttachRequest {
            size: size_of::<AttachRequest>() as u32,
            location: make_location(&attachment.service, &attachment.bus_id),
            serial: to_field(&attachment.serial),
            socket_events: [1, 0, 0, 0],
        });
        let read_port = |reply: &[u8]| {
            let port = i32::from_le_bytes(reply.get(4..8)?.try_into().ok()?);
            (port > 0).then_some(port)
        };
        // Keeps the server alive if the cancellation comes after a successful attach, so that
        // dropping it finds and detaches the device
        let late: LateCompletion = Box::new({
            let attachment = attachment.clone();
            move |reply| {
                if let Some(port) = reply.ok().and_then(|reply| read_port(&reply)) {
                    attachment.port.store(port, Ordering::Release);
                }
            }
        });
        let attached = {
            let _lifecycle = LIFECYCLE.lock().unwrap();
            control(
                &attachment.device,
                ATTACH_ONCE,
                request,
                8,
                10_000,
                true,
                Some(late),
            )
        };
        let port = read_port(&attached.ok()?)?;
        attachment.port.store(port, Ordering::Release);
        let controller = Controller(attachment);
        controller.is_connected().then_some(controller)
    }

    pub fn set_report(&self, report: [u8; 64]) {
        if let Some(link) = &self.0.link {
            *link.report.lock().unwrap() = report;
        }
    }

    pub fn is_connected(&self) -> bool {
        self.0
            .link
            .as_ref()
            .is_some_and(|link| link.imported.load(Ordering::Acquire))
    }

    /// Waits until Windows has started both the HID and the audio function
    pub fn wait_until_ready(&self, timeout: Duration) -> bool {
        struct Com(WindowsResult<()>);
        impl Drop for Com {
            fn drop(&mut self) {
                if self.0.is_ok() {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let com = Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok());
        if com
            .0
            .as_ref()
            .is_err_and(|e| e.code() != RPC_E_CHANGED_MODE)
        {
            return false;
        }
        let Ok(enumerator) = (unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }) else {
            return false;
        };
        let started = Instant::now();
        while self.is_connected() {
            let is_ready = find_device(self.0.host_node, self.0.port.load(Ordering::Acquire))
                .filter(|device| has_started_hid(*device))
                .and_then(get_container)
                .is_some_and(|container| has_audio(&enumerator, &container));
            if is_ready {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
            if started.elapsed() >= timeout {
                break;
            }
        }
        false
    }
}

impl Attachment {
    fn cancel_attach(&self) {
        cancel_attach(&self.device, &self.service, &self.bus_id);
    }

    fn detach(&self) {
        for capacity in (2..=10).map(|power| 1 << power) {
            let devices = match list_devices(&self.device, capacity) {
                Err(e) if e == ERROR_INSUFFICIENT_BUFFER.0 => continue,
                devices => devices.unwrap_or_default(),
            };
            // A port number is reused after removal
            let device = devices.iter().find(|device| {
                let holds = |field: &[u8], text: &str| {
                    field.starts_with(text.as_bytes()) && field.get(text.len()) == Some(&0)
                };
                device.location.port > 0
                    && holds(&device.location.host, LOCALHOST)
                    && holds(&device.location.service, &self.service)
                    && holds(&device.location.bus_id, &self.bus_id)
                    && holds(&device.serial, &self.serial)
            });
            if let Some(device) = device {
                let request = make_detach_request(device.location.port);
                let _ = control(&self.device, DETACH, request, 0, 2000, true, None);
            }
            return;
        }
    }

    /// Detaching goes through a sequential queue, canceling attach attempts through a parallel
    /// one. The driver rejects a detach of an impossible port once the earlier ones for lost
    /// sockets are done. Zero or a negative port would detach every device.
    fn wait_for_detach(&self) {
        let Ok(device) = self.device.try_clone() else {
            return;
        };
        let (service, bus_id) = (self.service.clone(), self.bus_id.clone());
        let late: LateCompletion = Box::new(move |result| {
            if result == Err(ERROR_INVALID_PARAMETER.0) {
                cancel_attach(&device, &service, &bus_id);
            }
        });
        // A canceled request would not wait for the queue
        let request = make_detach_request(i32::MAX);
        let _ = control(&self.device, DETACH, request, 0, 2000, false, Some(late));
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        {
            let _lifecycle = LIFECYCLE.lock().unwrap();
            self.cancel_attach();
            self.detach();
        }
        if let Some(link) = self.link.take() {
            link.stopping.store(true, Ordering::Release);
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
        }
        // The driver tries to attach again once it lost the socket
        let _lifecycle = LIFECYCLE.lock().unwrap();
        self.detach();
        self.wait_for_detach();
        self.cancel_attach();
    }
}

fn listen() -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    let raw = SOCKET(socket.as_raw_socket() as usize);
    if unsafe {
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            Some(&1u32.to_le_bytes()),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    socket.bind(&SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into())?;
    socket.listen(1)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Waits a millisecond for the socket to be readable, or writable if wanted
fn wait_for_socket(socket: &impl AsRawSocket, writable: bool) -> bool {
    let mut poll = WSAPOLLFD {
        fd: SOCKET(socket.as_raw_socket() as usize),
        events: POLLRDNORM,
        revents: Default::default(),
    };
    if writable {
        poll.events.0 |= POLLWRNORM.0;
    }
    (unsafe { WSAPoll(&mut poll, 1, 1) }) >= 0
}

impl Link {
    fn serve(&self, slot_number: u8) {
        let mut connection = loop {
            if self.stopping.load(Ordering::Acquire) || !wait_for_socket(&self.listener, false) {
                return;
            }
            match self.listener.accept() {
                Ok((connection, SocketAddr::V4(peer))) if *peer.ip() == Ipv4Addr::LOCALHOST => {
                    break connection;
                }
                Ok(_) | Err(_) => {}
            }
        };
        self.exchange(&mut connection, slot_number);
        let _lifecycle = LIFECYCLE.lock().unwrap();
        self.imported.store(false, Ordering::Release);
        let _ = connection.shutdown(std::net::Shutdown::Both);
        drop(connection);
    }

    fn exchange(&self, connection: &mut TcpStream, slot_number: u8) {
        if connection.set_nonblocking(true).is_err() || connection.set_nodelay(true).is_err() {
            return;
        }
        let mut session = Session::new(slot_number);
        let started = Instant::now();
        let mut outgoing = Vec::new();
        let mut sent = 0;
        let mut incoming = [0; 8192];
        while !self.stopping.load(Ordering::Acquire) {
            let report = *self.report.lock().unwrap();
            session.poll(&report, Instant::now());
            self.deliver(&mut session);
            let generated = session.take_output();
            if outgoing.len() - sent + generated.len() > 4 * 1024 * 1024 {
                return;
            }
            if !generated.is_empty() {
                outgoing.drain(..sent);
                sent = 0;
                outgoing.extend(generated);
            }
            if session.is_finished() && sent == outgoing.len() {
                return;
            }
            self.imported
                .store(session.is_imported(), Ordering::Release);
            if !session.is_imported() && started.elapsed() >= Duration::from_secs(10) {
                return;
            }
            if !wait_for_socket(connection, sent < outgoing.len()) {
                return;
            }
            if sent < outgoing.len() {
                match connection.write(&outgoing[sent..]) {
                    Ok(0) => return,
                    Ok(size) => sent += size,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => return,
                }
            }
            // Bounded, so that scheduled transfers still complete in time
            for _ in 0..8 {
                let speaker_incarnation = self
                    .slot
                    .upgrade()
                    .map_or(0, |slot| slot.get_speaker_incarnation());
                match connection.read(&mut incoming) {
                    Ok(0) => return,
                    Ok(size) => {
                        let received = &incoming[..size];
                        let now = Instant::now();
                        let alive = session.feed(received, speaker_incarnation, &report, now);
                        self.deliver(&mut session);
                        if !alive {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => return,
                }
            }
        }
    }

    fn deliver(&self, session: &mut Session) {
        let events = session.take_events();
        if events.is_empty() {
            return;
        }
        let Some(slot) = self.slot.upgrade() else {
            return;
        };
        for event in events {
            match event {
                Event::HidOutput(report) => slot.apply_output(&report),
                Event::HapticsPcm(samples) => slot.raise_haptics(&samples),
                Event::SpeakerPcm(samples, incarnation) => {
                    slot.raise_speaker(&samples, incarnation)
                }
            }
        }
    }
}

fn list_children(node: u32) -> impl Iterator<Item = u32> {
    let mut child = 0;
    let first = (unsafe { CM_Get_Child(&mut child, node, 0) } == CR_SUCCESS).then_some(child);
    std::iter::successors(first, |previous| {
        let mut next = 0;
        (unsafe { CM_Get_Sibling(&mut next, *previous, 0) } == CR_SUCCESS).then_some(next)
    })
}

fn read_registry_property<T: Default>(node: u32, property: u32) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    let result = unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            node,
            property,
            None,
            Some(ptr::from_mut(&mut value).cast::<c_void>()),
            &mut size,
            0,
        )
    };
    (result == CR_SUCCESS).then_some(value)
}

/// The device at the port of our host controller. The vendor and product alone could be a real
/// DualSense or another session's.
fn find_device(host_node: u32, port: i32) -> Option<u32> {
    list_children(host_node)
        .take(32)
        .flat_map(|hub| list_children(hub).take(256))
        .find(|device| {
            let mut id = [0; 200];
            const PREFIX: &str = r"USB\VID_054C&PID_0CE6\";
            (unsafe { CM_Get_Device_IDW(*device, &mut id, 0) }) == CR_SUCCESS
                && String::from_utf16_lossy(&id[..PREFIX.len()]).eq_ignore_ascii_case(PREFIX)
                && read_registry_property::<u32>(*device, CM_DRP_ADDRESS) == Some(port as u32)
        })
}

fn has_started_hid(device: u32) -> bool {
    let mut nodes = vec![(device, 0)];
    for _ in 0..64 {
        let Some((node, depth)) = nodes.pop() else {
            break;
        };
        let class = read_registry_property::<[u16; 32]>(node, CM_DRP_CLASS)
            .map(|class| String::from_utf16_lossy(&class));
        let mut status = CM_DEVNODE_STATUS_FLAGS::default();
        let mut problem = CM_PROB::default();
        if class.is_some_and(|class| {
            class
                .trim_end_matches('\0')
                .eq_ignore_ascii_case("HIDClass")
        }) && unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) } == CR_SUCCESS
            && status.0 & DN_STARTED.0 != 0
            && problem.0 == 0
        {
            return true;
        }
        if depth < 8 {
            nodes.extend(list_children(node).take(32).map(|child| (child, depth + 1)));
        }
    }
    false
}

/// Audio endpoints are software devices, which only share the container with the physical one
const CONTAINER_ID: GUID = GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c);

fn get_container(device: u32) -> Option<GUID> {
    let key = DEVPROPKEY {
        fmtid: CONTAINER_ID,
        pid: 2,
    };
    let mut container = GUID::zeroed();
    let mut size = size_of::<GUID>() as u32;
    let mut kind = DEVPROPTYPE::default();
    let result = unsafe {
        CM_Get_DevNode_PropertyW(
            device,
            &key,
            &mut kind,
            Some(ptr::from_mut(&mut container).cast()),
            &mut size,
            0,
        )
    };
    (result == CR_SUCCESS && kind == DEVPROP_TYPE_GUID).then_some(container)
}

fn has_audio(enumerator: &IMMDeviceEnumerator, container: &GUID) -> bool {
    let Ok(endpoints) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
    else {
        return false;
    };
    (0..unsafe { endpoints.GetCount() }.unwrap_or(0).min(1024))
        .filter_map(|index| unsafe { endpoints.Item(index) }.ok())
        .any(|endpoint| is_controller_audio(&endpoint, container).unwrap_or(false))
}

fn is_controller_audio(endpoint: &IMMDevice, container: &GUID) -> WindowsResult<bool> {
    let key = PROPERTYKEY {
        fmtid: CONTAINER_ID,
        pid: 2,
    };
    unsafe {
        let value = endpoint.OpenPropertyStore(STGM_READ)?.GetValue(&key)?;
        let value = &value.Anonymous.Anonymous;
        if value.vt != VT_CLSID
            || value.Anonymous.puuid.is_null()
            || *value.Anonymous.puuid != *container
        {
            return Ok(false);
        }
        let format = endpoint
            .Activate::<IAudioClient>(CLSCTX_ALL, None)?
            .GetMixFormat()?;
        // WAVEFORMATEX is packed
        let (channels, rate) = ((*format).nChannels, (*format).nSamplesPerSec);
        CoTaskMemFree(Some(format.cast()));
        Ok((channels, rate) == (4, 48000))
    }
}
