//! Our virtual display driver's control device: libvirtualdisplay's control protocol
//! (control_protocol.h, control_client.cpp, windows_control_client.cpp)

use std::mem::{self, ManuallyDrop, MaybeUninit};
use std::os::windows::io::OwnedHandle;
use std::ptr;
use std::sync::Arc;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    ERROR_TIMEOUT, GENERIC_READ, GENERIC_WRITE, LUID, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, PCWSTR};

use crate::vdriver::{DevInfo, get_last_error};
use crate::win::{borrow, own};

const DEVICE_INTERFACE: GUID = GUID::from_u128(0x5f894d6c_3a69_48a2_86ef_e4c671932d63);
const API_NAMESPACE: GUID = GUID::from_u128(0xa2864284_77fe_4336_a828_00feec89ebac);
pub const PROTOCOL_MAJOR: u16 = 3;
pub const MINIMUM_COMPATIBLE_MINOR: u16 = 6;
/// Requested-resolution catalogs and frame transport
const CATALOG_MINOR: u16 = 8;
pub const DISPLAY_NAME_CHARS: usize = 32;
pub const MIN_OPAQUE_LEASE_ID: u64 = 0x6000_0000_0000_0000;
pub const MAX_DISPLAY_STATE_ENTRIES: usize = 16;
pub const KIND_TEMPORARY: u32 = 2;
pub const CREATE_FLAG_REQUESTED_RESOLUTION_ONLY: u32 = 2;
pub const STATE_FLAG_REQUESTED_RESOLUTION_ONLY: u32 = 4;
pub const FRAME_TRANSPORT_KEYED_MUTEX_RING: u64 = 1;
pub const FRAME_RING_SLOTS: u32 = 4;
pub const FRAME_WIRE_VERSION: u32 = 1;
const IO_TIMEOUT_MS: u32 = 30_000;
const IO_CANCEL_WAIT_MS: u32 = 1_000;

pub const fn ioctl_code(function: u32, access: u32) -> u32 {
    (0x22 << 16) | (access << 14) | (function << 2)
}

const IOCTL_GET_PROTOCOL_VERSION: u32 = ioctl_code(0x900, 0);
const IOCTL_REMOVE_TEMPORARY_DISPLAY: u32 = ioctl_code(0x902, 3);
const IOCTL_FEED_LEASE: u32 = ioctl_code(0x903, 3);
const IOCTL_QUERY_LEASE: u32 = ioctl_code(0x905, 1);
const IOCTL_SET_PERMANENT_DISPLAY_COUNT: u32 = ioctl_code(0x906, 3);
const IOCTL_QUERY_PERMANENT_DISPLAY_COUNT: u32 = ioctl_code(0x907, 1);
const IOCTL_QUERY_DISPLAY_STATE: u32 = ioctl_code(0x908, 1);
const IOCTL_SET_RENDER_ADAPTER: u32 = ioctl_code(0x90b, 2);
const IOCTL_CREATE_TEMPORARY_DISPLAY_OWNED: u32 = ioctl_code(0x90c, 3);
const IOCTL_RECLAIM_TEMPORARY_DISPLAY: u32 = ioctl_code(0x90d, 3);
const IOCTL_QUERY_FRAME_TRANSPORT_CAPABILITIES: u32 = ioctl_code(0x90e, 1);
const IOCTL_QUERY_FRAME_TRANSPORT_TARGET: u32 = ioctl_code(0x911, 1);

/// A plain wire struct starting with the API namespace; all zeroes is valid
///
/// # Safety
/// The type must be repr(C), contain only integers and arrays of them, and start with a GUID
pub unsafe trait Message: Copy + 'static {
    fn new() -> Self {
        let mut message: Self = unsafe { MaybeUninit::zeroed().assume_init() };
        unsafe {
            ptr::from_mut(&mut message)
                .cast::<GUID>()
                .write(API_NAMESPACE)
        };
        message
    }

    fn has_valid_namespace(&self) -> bool {
        (unsafe { ptr::from_ref(self).cast::<GUID>().read() }) == API_NAMESPACE
    }
}

pub type OwnerCapability = [u8; 32];

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProtocolVersion {
    api_namespace: GUID,
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    reserved: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CreateRequest {
    api_namespace: GUID,
    pub lease_id: u64,
    pub display_id: u64,
    pub width: u32,
    pub height: u32,
    pub physical_width_mm: u32,
    pub physical_height_mm: u32,
    pub refresh_millihz: u32,
    pub timeout_ms: u32,
    pub display_name: [u8; DISPLAY_NAME_CHARS],
    pub flags: u32,
    pub hdr_max_nits: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CreateResult {
    api_namespace: GUID,
    pub lease_id: u64,
    pub display_id: u64,
    pub adapter_luid: LUID,
    pub target_id: u32,
    connector_index: u32,
    effective_timeout_ms: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CreateOwnedRequest {
    pub display: CreateRequest,
    pub owner: OwnerCapability,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ReclaimRequest {
    api_namespace: GUID,
    pub display_id: u64,
    pub new_lease_id: u64,
    pub timeout_ms: u32,
    reserved: u32,
    pub owner: OwnerCapability,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ReclaimResult {
    api_namespace: GUID,
    pub lease_id: u64,
    pub display_id: u64,
    connector_index: u32,
    effective_timeout_ms: u32,
    temporary_display_count: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LeaseDisplayRequest {
    api_namespace: GUID,
    pub lease_id: u64,
    pub display_id: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LeaseRequest {
    api_namespace: GUID,
    pub lease_id: u64,
    pub timeout_ms: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct QueryLeaseResult {
    api_namespace: GUID,
    lease_id: u64,
    temporary_display_count: u32,
    effective_timeout_ms: u32,
    remaining_ms: u32,
    pub lease_exists: u32,
    pending_departure_count: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PermanentCountRequest {
    api_namespace: GUID,
    display_count: u32,
    flags: u32,
    width: u32,
    height: u32,
    physical_width_mm: u32,
    physical_height_mm: u32,
    refresh_millihz: u32,
    display_name: [u8; DISPLAY_NAME_CHARS],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PermanentCountResult {
    api_namespace: GUID,
    pub current: u32,
    pub max: u32,
    pub temporary: u32,
    width: u32,
    height: u32,
    physical_width_mm: u32,
    physical_height_mm: u32,
    refresh_millihz: u32,
    display_name: [u8; DISPLAY_NAME_CHARS],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DisplayStateEntry {
    pub kind: u32,
    pub flags: u32,
    pub lease_id: u64,
    pub display_id: u64,
    container_id: GUID,
    connector_index: u32,
    product_code: u32,
    serial_number: u32,
    pub width: u32,
    pub height: u32,
    physical_width_mm: u32,
    physical_height_mm: u32,
    pub refresh_millihz: u32,
    display_name: [u8; DISPLAY_NAME_CHARS],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DisplayState {
    api_namespace: GUID,
    permanent_display_count: u32,
    temporary_display_count: u32,
    pub entry_count: u32,
    reserved: u32,
    pub entries: [DisplayStateEntry; MAX_DISPLAY_STATE_ENTRIES],
}

impl DisplayState {
    /// The reported entries, at most the array's
    pub fn get_entries(&self) -> &[DisplayStateEntry] {
        &self.entries[..(self.entry_count as usize).min(MAX_DISPLAY_STATE_ENTRIES)]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SetRenderAdapterRequest {
    api_namespace: GUID,
    adapter_luid: LUID,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FrameTransportCapabilities {
    api_namespace: GUID,
    version: u32,
    size: u32,
    pub capabilities: u64,
    pub max_ring_slots: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FrameTransportTargetRequest {
    api_namespace: GUID,
    version: u32,
    size: u32,
    pub lease_id: u64,
    pub display_id: u64,
    pub owner: OwnerCapability,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FrameTransportTarget {
    api_namespace: GUID,
    version: u32,
    size: u32,
    pub lease_id: u64,
    pub display_id: u64,
    pub display_generation: u64,
    pub width: u32,
    pub height: u32,
    pub adapter_luid: LUID,
    pub format: u32,
    pub color_space: u32,
}

unsafe impl Message for ProtocolVersion {}
unsafe impl Message for CreateRequest {}
unsafe impl Message for CreateResult {}
unsafe impl Message for ReclaimRequest {}
unsafe impl Message for ReclaimResult {}
unsafe impl Message for LeaseDisplayRequest {}
unsafe impl Message for LeaseRequest {}
unsafe impl Message for QueryLeaseResult {}
unsafe impl Message for PermanentCountRequest {}
unsafe impl Message for PermanentCountResult {}
unsafe impl Message for DisplayState {}
unsafe impl Message for SetRenderAdapterRequest {}
unsafe impl Message for FrameTransportCapabilities {}
unsafe impl Message for FrameTransportTargetRequest {}
unsafe impl Message for FrameTransportTarget {}

const _: () = {
    assert!(size_of::<ProtocolVersion>() == 24);
    assert!(size_of::<CreateRequest>() == 96);
    assert!(size_of::<CreateResult>() == 56);
    assert!(size_of::<CreateOwnedRequest>() == 128);
    assert!(size_of::<ReclaimRequest>() == 72);
    assert!(size_of::<ReclaimResult>() == 48);
    assert!(size_of::<SetRenderAdapterRequest>() == 32);
    assert!(size_of::<LeaseDisplayRequest>() == 32);
    assert!(size_of::<LeaseRequest>() == 32);
    assert!(size_of::<QueryLeaseResult>() == 48);
    assert!(size_of::<PermanentCountRequest>() == 76);
    assert!(size_of::<PermanentCountResult>() == 80);
    assert!(size_of::<DisplayStateEntry>() == 104);
    assert!(size_of::<DisplayState>() == 1696);
    assert!(size_of::<FrameTransportCapabilities>() == 40);
    assert!(size_of::<FrameTransportTargetRequest>() == 72);
    assert!(size_of::<FrameTransportTarget>() == 72);
};

impl LeaseRequest {
    pub fn of(lease_id: u64, timeout_ms: u32) -> Self {
        Self {
            lease_id,
            timeout_ms,
            ..Self::new()
        }
    }
}

impl LeaseDisplayRequest {
    pub fn of(lease_id: u64, display_id: u64) -> Self {
        Self {
            lease_id,
            display_id,
            ..Self::new()
        }
    }
}

impl ReclaimRequest {
    pub fn of(display_id: u64, new_lease_id: u64, timeout_ms: u32, owner: OwnerCapability) -> Self {
        Self {
            display_id,
            new_lease_id,
            timeout_ms,
            owner,
            ..Self::new()
        }
    }
}

impl FrameTransportTargetRequest {
    pub fn of(lease_id: u64, display_id: u64, owner: OwnerCapability) -> Self {
        Self {
            version: FRAME_WIRE_VERSION,
            size: size_of::<Self>() as u32,
            lease_id,
            display_id,
            owner,
            ..Self::new()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Success,
    TransportFailed,
    InvalidOutput,
    ProtocolIncompatible,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::TransportFailed => "transport_failed",
            Self::InvalidOutput => "invalid_output",
            Self::ProtocolIncompatible => "protocol_incompatible",
        }
    }
}

/// A request's outcome: the reply is zeroed unless it arrived
pub struct Reply<T> {
    pub status: Status,
    pub value: T,
    pub native_error: u32,
}

impl<T> Reply<T> {
    pub fn is_ok(&self) -> bool {
        self.status == Status::Success
    }
}

pub fn as_bytes<T: Copy>(value: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(ptr::from_ref(value).cast(), size_of::<T>()) }
}

/// A request to the driver, which may write to the buffers until it completes
pub struct Request {
    overlapped: OVERLAPPED,
    event: OwnedHandle,
    input: Vec<u8>,
    output: Vec<u8>,
    device: Arc<OwnedHandle>,
}

// The raw handles and pointers in OVERLAPPED belong to the request
unsafe impl Send for Request {}

impl Request {
    /// The result must not be dropped before `is_done` or `finish`
    pub fn start(
        device: &Arc<OwnedHandle>,
        code: u32,
        input: &[u8],
        output_size: usize,
    ) -> Result<ManuallyDrop<Box<Self>>, u32> {
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|_| get_last_error())?;
        let mut request = ManuallyDrop::new(Box::new(Self {
            overlapped: OVERLAPPED {
                hEvent: event,
                ..Default::default()
            },
            event: own(event),
            input: input.to_vec(),
            output: vec![0; output_size],
            device: device.clone(),
        }));
        let started = unsafe {
            DeviceIoControl(
                borrow(device),
                code,
                (!input.is_empty()).then_some(request.input.as_ptr().cast()),
                input.len() as u32,
                (output_size != 0).then_some(request.output.as_mut_ptr().cast()),
                output_size as u32,
                None,
                Some(&mut request.overlapped),
            )
        };
        if started.is_err() {
            let error = get_last_error();
            if error != ERROR_IO_PENDING.0 {
                drop(ManuallyDrop::into_inner(request));
                return Err(error);
            }
        }
        Ok(request)
    }

    pub fn cancel(&self) {
        let _ = unsafe { CancelIoEx(borrow(&self.device), Some(&self.overlapped)) };
    }

    pub fn is_done(&self, timeout_ms: u32) -> bool {
        (unsafe { WaitForSingleObject(borrow(&self.event), timeout_ms) }) == WAIT_OBJECT_0
    }

    /// Blocks until the driver is done with it. The bytes returned, else the Win32 error.
    pub fn finish(mut self: Box<Self>) -> Result<Vec<u8>, u32> {
        let mut size = 0;
        unsafe { GetOverlappedResult(borrow(&self.device), &self.overlapped, &mut size, true) }
            .map_err(|_| get_last_error())?;
        if size as usize > self.output.len() {
            return Err(ERROR_INVALID_DATA.0);
        }
        self.output.truncate(size as usize);
        Ok(self.output)
    }
}

fn decode<O: Message>(result: Result<Vec<u8>, u32>) -> Reply<O> {
    let reply = |status, value| Reply {
        status,
        value,
        native_error: 0,
    };
    match result {
        Err(error) => Reply {
            native_error: error,
            ..reply(Status::TransportFailed, O::new())
        },
        Ok(bytes) if bytes.len() != size_of::<O>() => reply(Status::InvalidOutput, O::new()),
        Ok(bytes) => {
            let output = unsafe { bytes.as_ptr().cast::<O>().read_unaligned() };
            if output.has_valid_namespace() {
                reply(Status::Success, output)
            } else {
                reply(Status::ProtocolIncompatible, output)
            }
        }
    }
}

fn check_protocol_version(mut reply: Reply<ProtocolVersion>) -> Reply<ProtocolVersion> {
    if reply.is_ok()
        && (reply.value.major != PROTOCOL_MAJOR || reply.value.minor < MINIMUM_COMPATIBLE_MINOR)
    {
        reply.status = Status::ProtocolIncompatible;
    }
    reply
}

/// `exchange` sends a request without input and gets that many bytes
pub fn query_frame_transport_capabilities(
    exchange: impl Fn(u32, usize) -> Result<Vec<u8>, u32>,
) -> Reply<FrameTransportCapabilities> {
    let version = check_protocol_version(decode(exchange(
        IOCTL_GET_PROTOCOL_VERSION,
        size_of::<ProtocolVersion>(),
    )));
    if !version.is_ok() {
        return Reply {
            status: version.status,
            value: FrameTransportCapabilities::new(),
            native_error: version.native_error,
        };
    }
    if version.value.minor < CATALOG_MINOR {
        // Older signed drivers keep their normal display/capture path
        return Reply {
            status: Status::Success,
            value: unsafe { mem::zeroed() },
            native_error: 0,
        };
    }
    let mut reply: Reply<FrameTransportCapabilities> = decode(exchange(
        IOCTL_QUERY_FRAME_TRANSPORT_CAPABILITIES,
        size_of::<FrameTransportCapabilities>(),
    ));
    let value = &reply.value;
    if reply.is_ok()
        && (value.version != FRAME_WIRE_VERSION
            || value.size != size_of::<FrameTransportCapabilities>() as u32
            || value.reserved != 0
            || (value.capabilities & FRAME_TRANSPORT_KEYED_MUTEX_RING != 0
                && value.max_ring_slots != FRAME_RING_SLOTS))
    {
        reply.status = Status::InvalidOutput;
    }
    reply
}

/// An open control device
pub struct Transport(Arc<OwnedHandle>);

impl Transport {
    pub fn into_handle(self) -> Arc<OwnedHandle> {
        self.0
    }

    pub fn cancel_pending_io(&self) {
        let _ = unsafe { CancelIoEx(borrow(&self.0), None) };
    }

    /// The bytes returned, else the Win32 error
    fn ioctl(&self, code: u32, input: &[u8], output_size: usize) -> Result<Vec<u8>, u32> {
        let request = Request::start(&self.0, code, input, output_size)?;
        if !request.is_done(IO_TIMEOUT_MS) {
            request.cancel();
            if !request.is_done(IO_CANCEL_WAIT_MS) {
                // Leaked if the thread doesn't start: the driver may still write to it
                let _ = std::thread::Builder::new()
                    .spawn(move || ManuallyDrop::into_inner(request).finish());
                return Err(ERROR_TIMEOUT.0);
            }
            let _ = ManuallyDrop::into_inner(request).finish();
            return Err(ERROR_TIMEOUT.0);
        }
        ManuallyDrop::into_inner(request).finish()
    }

    fn call<O: Message>(&self, code: u32, input: &[u8]) -> Reply<O> {
        decode(self.ioctl(code, input, size_of::<O>()))
    }

    fn call_no_output(&self, code: u32, input: &[u8]) -> Reply<()> {
        let (status, native_error) = match self.ioctl(code, input, 0) {
            Err(error) => (Status::TransportFailed, error),
            Ok(_) => (Status::Success, 0),
        };
        Reply {
            status,
            value: (),
            native_error,
        }
    }

    pub fn query_protocol_version(&self) -> Reply<ProtocolVersion> {
        check_protocol_version(self.call(IOCTL_GET_PROTOCOL_VERSION, &[]))
    }

    /// Whether the producer takes requested-resolution catalogs (control 3.8)
    pub fn supports_catalog(&self) -> bool {
        let version = self.query_protocol_version();
        version.is_ok() && version.value.major == 3 && version.value.minor >= CATALOG_MINOR
    }

    pub fn query_frame_transport_capabilities(&self) -> Reply<FrameTransportCapabilities> {
        query_frame_transport_capabilities(|code, size| self.ioctl(code, &[], size))
    }

    pub fn query_frame_transport_target(
        &self,
        request: &FrameTransportTargetRequest,
    ) -> Reply<FrameTransportTarget> {
        let version = self.query_protocol_version();
        let fail = |status, native_error| Reply {
            status,
            value: FrameTransportTarget::new(),
            native_error,
        };
        if !version.is_ok() {
            return fail(version.status, version.native_error);
        }
        if version.value.minor < CATALOG_MINOR {
            return fail(Status::ProtocolIncompatible, 0);
        }
        if request.lease_id == 0 || request.display_id == 0 || request.owner == [0; 32] {
            return fail(Status::InvalidOutput, 0);
        }
        let mut reply: Reply<FrameTransportTarget> =
            self.call(IOCTL_QUERY_FRAME_TRANSPORT_TARGET, as_bytes(request));
        let target = &reply.value;
        let valid = target.version == FRAME_WIRE_VERSION
            && target.size == size_of::<FrameTransportTarget>() as u32
            && target.lease_id == request.lease_id
            && target.display_id == request.display_id
            && target.display_generation != 0
            && is_valid_size(target.width, target.height)
            && (target.adapter_luid.LowPart != 0 || target.adapter_luid.HighPart != 0)
            && matches!((target.format, target.color_space), (87, 0) | (10, 1));
        if reply.is_ok() && !valid {
            reply.status = Status::InvalidOutput;
        }
        reply
    }

    pub fn create_owned(&self, request: &CreateOwnedRequest) -> Reply<CreateResult> {
        self.call(IOCTL_CREATE_TEMPORARY_DISPLAY_OWNED, as_bytes(request))
    }

    pub fn reclaim(&self, request: &ReclaimRequest) -> Reply<ReclaimResult> {
        self.call(IOCTL_RECLAIM_TEMPORARY_DISPLAY, as_bytes(request))
    }

    pub fn remove(&self, request: &LeaseDisplayRequest) -> Reply<()> {
        self.call_no_output(IOCTL_REMOVE_TEMPORARY_DISPLAY, as_bytes(request))
    }

    pub fn feed_lease(&self, request: &LeaseRequest) -> Reply<()> {
        self.call_no_output(IOCTL_FEED_LEASE, as_bytes(request))
    }

    pub fn query_lease(&self, request: &LeaseRequest) -> Reply<QueryLeaseResult> {
        self.call(IOCTL_QUERY_LEASE, as_bytes(request))
    }

    /// With the driver's default 1920x1080@60 "Sunshine Display" profile
    pub fn set_permanent_count(&self, count: u32) -> Reply<PermanentCountResult> {
        let mut display_name = [0; DISPLAY_NAME_CHARS];
        display_name[..16].copy_from_slice(b"Sunshine Display");
        let request = PermanentCountRequest {
            display_count: count,
            width: 1920,
            height: 1080,
            physical_width_mm: 600,
            physical_height_mm: 340,
            refresh_millihz: 60_000,
            display_name,
            ..PermanentCountRequest::new()
        };
        self.call(IOCTL_SET_PERMANENT_DISPLAY_COUNT, as_bytes(&request))
    }

    pub fn query_permanent_count(&self) -> Reply<PermanentCountResult> {
        self.call(IOCTL_QUERY_PERMANENT_DISPLAY_COUNT, &[])
    }

    pub fn query_display_state(&self) -> Reply<DisplayState> {
        self.call(IOCTL_QUERY_DISPLAY_STATE, &[])
    }

    pub fn set_render_adapter(&self, luid: LUID) -> Reply<()> {
        let request = SetRenderAdapterRequest {
            adapter_luid: luid,
            ..SetRenderAdapterRequest::new()
        };
        self.call_no_output(IOCTL_SET_RENDER_ADAPTER, as_bytes(&request))
    }
}

fn is_valid_size(width: u32, height: u32) -> bool {
    (320..=7680).contains(&width) && (200..=4320).contains(&height)
}

/// Whether the driver accepts the mode in a create descriptor
pub fn is_valid_descriptor(width: u32, height: u32, refresh_millihz: u32) -> bool {
    is_valid_size(width, height)
        && refresh_millihz >= 1
        && u64::from(width) * u64::from(height) <= 7680 * 4320
}

/// The device interface paths with whether each opens; the enumeration's Win32 error
pub fn enumerate_devices() -> (Vec<(Vec<u16>, bool)>, u32) {
    let (paths, error) = enumerate_device_paths();
    let devices = paths
        .into_iter()
        .map(|path| {
            let openable = open_path(&path, FILE_ATTRIBUTE_NORMAL).is_some();
            (path, openable)
        })
        .collect();
    (devices, error)
}

/// NUL-terminated paths and the last Win32 error
fn enumerate_device_paths() -> (Vec<Vec<u16>>, u32) {
    let info = match unsafe {
        SetupDiGetClassDevsW(
            Some(&DEVICE_INTERFACE),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    } {
        Ok(info) => DevInfo(info),
        Err(_) => return (Vec::new(), get_last_error()),
    };
    let mut paths = Vec::new();
    let mut error = ERROR_FILE_NOT_FOUND.0;
    for index in 0.. {
        let mut interface = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        if unsafe {
            SetupDiEnumDeviceInterfaces(info.0, None, &DEVICE_INTERFACE, index, &mut interface)
        }
        .is_err()
        {
            let last = get_last_error();
            error = if last != ERROR_NO_MORE_ITEMS.0 {
                last
            } else if paths.is_empty() {
                ERROR_FILE_NOT_FOUND.0
            } else {
                ERROR_SUCCESS.0
            };
            break;
        }
        let mut size = 0;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(info.0, &interface, None, 0, Some(&mut size), None)
        };
        if (size as usize) < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
            error = if size == 0 {
                get_last_error()
            } else {
                ERROR_INVALID_DATA.0
            };
            continue;
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let detail = buffer
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe { (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 };
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info.0,
                &interface,
                Some(detail),
                size,
                Some(&mut size),
                None,
            )
        }
        .is_err()
        {
            error = get_last_error();
            continue;
        }
        let path = PCWSTR(unsafe { ptr::addr_of!((*detail).DevicePath) }.cast());
        paths.push(
            unsafe { path.as_wide() }
                .iter()
                .copied()
                .chain([0])
                .collect(),
        );
        error = ERROR_SUCCESS.0;
    }
    (paths, error)
}

fn open_path(path: &[u16], flags: FILE_FLAGS_AND_ATTRIBUTES) -> Option<OwnedHandle> {
    unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }
    .ok()
    .filter(|handle| !handle.is_invalid())
    .map(own)
}

/// The device at the NUL-terminated path
pub fn open(path: &[u16]) -> Option<Transport> {
    open_path(path, FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED)
        .map(|device| Transport(Arc::new(device)))
}

/// The first device that opens with its NUL-terminated path, else the Win32 error
pub fn open_first() -> Result<(Transport, Vec<u16>), u32> {
    let (paths, mut error) = enumerate_device_paths();
    for path in paths {
        match open(&path) {
            Some(transport) => return Ok((transport, path)),
            None => error = get_last_error(),
        }
    }
    if error == ERROR_SUCCESS.0 || error == ERROR_NO_MORE_ITEMS.0 {
        error = ERROR_FILE_NOT_FOUND.0;
    }
    Err(error)
}

/// The ContainerID the driver gives a temporary display's monitor
pub fn get_container_id(display_id: u64) -> GUID {
    let byte = |shift: u32| (display_id >> shift) as u8;
    GUID {
        data1: 0x9161_d0d5,
        data2: (display_id >> 48) as u16,
        data3: (display_id >> 32) as u16,
        data4: [0x93, 0x7d, byte(24), byte(16), byte(8), byte(0), 0x53, 0x44],
    }
}
