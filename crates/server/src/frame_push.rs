//! Frames our virtual display driver pushes: the ring of shared textures it writes to and the
//! requests that register and clear it (frame_transport_protocol.h)

use std::ffi::{c_int, c_void};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::thread::sleep;
use std::time::{Duration, Instant};

use helper_ipc::wgc::acquire_mutex;
use log::{debug, info};
use windows::Win32::Foundation::{
    ERROR_BUSY, ERROR_INVALID_DATA, ERROR_IO_PENDING, ERROR_TIMEOUT, INVALID_HANDLE_VALUE, LUID,
    S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice, IDXGIKeyedMutex,
    IDXGIResource1,
};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, HRESULT, Interface, PCWSTR};

use crate::FramePushTarget;
use crate::vdcontrol::{
    self, FRAME_RING_SLOTS, FRAME_TRANSPORT_KEYED_MUTEX_RING, FRAME_WIRE_VERSION, Message,
    OwnerCapability, as_bytes, ioctl_code,
};
use crate::vdriver::get_last_error;
use crate::win::{borrow, own};

const SLOTS: usize = FRAME_RING_SLOTS as usize;
const IOCTL_REGISTER: u32 = ioctl_code(0x90f, 3);
const IOCTL_CLEAR: u32 = ioctl_code(0x910, 3);
const REQUEST_TIMEOUT_MS: u32 = 250;

#[repr(C)]
#[derive(Clone, Copy)]
struct RegisterRequest {
    api_namespace: GUID,
    version: u32,
    size: u32,
    lease_id: u64,
    display_id: u64,
    display_generation: u64,
    client_cookie: u64,
    owner: OwnerCapability,
    adapter_luid: LUID,
    width: u32,
    height: u32,
    format: u32,
    color_space: u32,
    slot_count: u32,
    metadata_bytes: u32,
    textures: [u64; SLOTS],
    metadata: u64,
    event: u64,
    reserved: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Ring {
    api_namespace: GUID,
    version: u32,
    size: u32,
    client_cookie: u64,
    display_generation: u64,
    ring_generation: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ClearRequest {
    ring: Ring,
    lease_id: u64,
    display_id: u64,
    owner: OwnerCapability,
    /// 1 cancels a registration without a reply, whose ring generation is 0
    flags: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SlotMetadata {
    client_cookie: u64,
    display_generation: u64,
    ring_generation: u64,
    sequence: u64,
    acquired_qpc: u64,
    reserved: u64,
}

/// The header never changes; a slot belongs to who holds its texture's keyed mutex
#[repr(C)]
#[derive(Clone, Copy)]
struct Metadata {
    api_namespace: GUID,
    version: u32,
    size: u32,
    client_cookie: u64,
    slots: [SlotMetadata; SLOTS],
    reserved: [u64; 484],
}

unsafe impl Message for RegisterRequest {}
unsafe impl Message for Ring {}
unsafe impl Message for ClearRequest {}
unsafe impl Message for Metadata {}

const _: () = {
    assert!(size_of::<RegisterRequest>() == 176);
    assert!(size_of::<Ring>() == 48);
    assert!(size_of::<ClearRequest>() == 104);
    assert!(size_of::<Metadata>() == 4096);
};

struct MetadataView(*mut Metadata);

impl Drop for MetadataView {
    fn drop(&mut self) {
        let view = MEMORY_MAPPED_VIEW_ADDRESS {
            Value: self.0.cast(),
        };
        let _ = unsafe { UnmapViewOfFile(view) };
    }
}

/// What the driver writes frames to. It has to outlive every request about it.
struct Resources {
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    slots: Vec<(ID3D11Texture2D, IDXGIKeyedMutex, OwnedHandle)>,
    copy: ID3D11Texture2D,
    metadata: MetadataView,
    metadata_mapping: OwnedHandle,
    event: OwnedHandle,
}

// D3D11 devices and resources are free-threaded, and only the capture thread uses the context
unsafe impl Send for Resources {}
unsafe impl Sync for Resources {}

impl Resources {
    fn create(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: &FramePushTarget,
        client_cookie: u64,
    ) -> windows::core::Result<Self> {
        let mut description = D3D11_TEXTURE2D_DESC {
            Width: target.width,
            Height: target.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT(target.format as i32),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0
                | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32,
            ..Default::default()
        };
        let create_texture = |description: &D3D11_TEXTURE2D_DESC| {
            let mut texture = None;
            unsafe { device.CreateTexture2D(description, None, Some(&mut texture)) }?;
            texture.ok_or_else(windows::core::Error::empty)
        };
        let mut slots = Vec::new();
        for _ in 0..SLOTS {
            let texture = create_texture(&description)?;
            let handle = unsafe {
                texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
                    None,
                    (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
                    PCWSTR::null(),
                )
            }?;
            let handle = own(handle);
            slots.push((texture.clone(), texture.cast()?, handle));
        }
        description.MiscFlags = 0;
        let copy = create_texture(&description)?;
        let size = size_of::<Metadata>();
        let metadata_mapping = own(unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size as u32,
                PCWSTR::null(),
            )
        }?);
        let access = FILE_MAP_READ | FILE_MAP_WRITE;
        let view = unsafe { MapViewOfFile(borrow(&metadata_mapping), access, 0, 0, size) };
        if view.Value.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let metadata = MetadataView(view.Value.cast());
        unsafe {
            metadata.0.write(Metadata {
                version: FRAME_WIRE_VERSION,
                size: size as u32,
                client_cookie,
                ..Metadata::new()
            })
        };
        Ok(Self {
            context: context.clone(),
            device: device.clone(),
            slots,
            copy,
            metadata,
            metadata_mapping,
            event: own(unsafe { CreateEventW(None, false, false, PCWSTR::null()) }?),
        })
    }

    fn release(&self, slot: usize) -> bool {
        fence(Ordering::SeqCst);
        unsafe { self.slots[slot].1.ReleaseSync(0) }.is_ok()
    }
}

/// A request to the driver, which owns the buffers until it completes
struct Request {
    overlapped: OVERLAPPED,
    event: OwnedHandle,
    input: Vec<u8>,
    output: Vec<u8>,
    device: Arc<OwnedHandle>,
    _resources: Arc<Resources>,
}

impl Request {
    fn start(
        device: &Arc<OwnedHandle>,
        code: u32,
        input: Vec<u8>,
        output_size: usize,
        resources: &Arc<Resources>,
    ) -> Result<Box<Self>, u32> {
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|_| get_last_error())?;
        let mut request = Box::new(Self {
            overlapped: OVERLAPPED {
                hEvent: event,
                ..Default::default()
            },
            event: own(event),
            input,
            output: vec![0; output_size],
            device: device.clone(),
            _resources: resources.clone(),
        });
        let started = unsafe {
            DeviceIoControl(
                borrow(device),
                code,
                Some(request.input.as_ptr().cast()),
                request.input.len() as u32,
                (output_size != 0).then_some(request.output.as_mut_ptr().cast()),
                output_size as u32,
                None,
                Some(&mut request.overlapped),
            )
        };
        match started {
            Err(_) if get_last_error() != ERROR_IO_PENDING.0 => Err(get_last_error()),
            _ => Ok(request),
        }
    }

    fn cancel(&self) {
        let _ = unsafe { CancelIoEx(borrow(&self.device), Some(&self.overlapped)) };
    }

    fn is_done(&self, timeout_ms: u32) -> bool {
        (unsafe { WaitForSingleObject(borrow(&self.event), timeout_ms) }) == WAIT_OBJECT_0
    }

    /// Blocks until the driver is done with it
    fn finish(self: Box<Self>) -> Result<Vec<u8>, u32> {
        let mut size = 0;
        unsafe { GetOverlappedResult(borrow(&self.device), &self.overlapped, &mut size, true) }
            .map_err(|_| get_last_error())?;
        if size as usize != self.output.len() {
            return Err(ERROR_INVALID_DATA.0);
        }
        Ok(self.output)
    }
}

/// Requests the driver hasn't finished in time, over all sessions
static STUCK_REQUESTS: AtomicUsize = AtomicUsize::new(0);

struct Endpoint {
    device: Arc<OwnedHandle>,
    is_stuck: Arc<AtomicBool>,
}

impl Endpoint {
    /// A request the driver doesn't finish in time is cancelled, and waited for on another
    /// thread, which then sends the clear request
    fn exchange(
        &self,
        code: u32,
        input: &[u8],
        output_size: usize,
        resources: &Arc<Resources>,
        clear: Option<ClearRequest>,
    ) -> Result<Vec<u8>, u32> {
        if self.is_stuck.load(Ordering::Acquire) || STUCK_REQUESTS.load(Ordering::Relaxed) >= 8 {
            return Err(ERROR_BUSY.0);
        }
        let request = Request::start(&self.device, code, input.to_vec(), output_size, resources)?;
        if request.is_done(REQUEST_TIMEOUT_MS) {
            return request.finish();
        }
        request.cancel();
        STUCK_REQUESTS.fetch_add(1, Ordering::Relaxed);
        self.is_stuck.store(true, Ordering::Release);
        let is_stuck = self.is_stuck.clone();
        let device = self.device.clone();
        let resources = resources.clone();
        // Leaked if the thread doesn't start: the driver may still write to it
        let request = Box::into_raw(request) as usize;
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = unsafe { Box::from_raw(request as *mut Request) }.finish();
            if let Some(clear) = clear
                && let Ok(request) = Request::start(
                    &device,
                    IOCTL_CLEAR,
                    as_bytes(&clear).to_vec(),
                    0,
                    &resources,
                )
            {
                if !request.is_done(REQUEST_TIMEOUT_MS) {
                    request.cancel();
                }
                let _ = request.finish();
            }
            STUCK_REQUESTS.fetch_sub(1, Ordering::Relaxed);
            is_stuck.store(false, Ordering::Release);
        });
        Err(ERROR_TIMEOUT.0)
    }
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
enum Status {
    Frame,
    NoFrame,
    /// The session is over
    Lost,
}

struct Active {
    resources: Arc<Resources>,
    ring: Ring,
    clear: ClearRequest,
}

/// Serves one capture thread
pub struct Session {
    endpoint: Endpoint,
    active: Option<Active>,
    last_sequence: u64,
    /// Of the frame in the copy that the wait for the first one left
    first_qpc: Option<u64>,
}

impl Session {
    fn start(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: &FramePushTarget,
        path: &[u16],
    ) -> Result<Self, String> {
        static NEXT_COOKIE: AtomicU64 = AtomicU64::new(1);
        let client_cookie = NEXT_COOKIE.fetch_add(1, Ordering::Relaxed);
        let adapter = device
            .cast::<IDXGIDevice>()
            .and_then(|device| unsafe { device.GetAdapter()?.GetDesc() })
            .map_err(|e| format!("finding the capture adapter failed: {e}"))?
            .AdapterLuid;
        let adapter_luid = LUID {
            LowPart: target.adapter_luid_low_part,
            HighPart: target.adapter_luid_high_part,
        };
        if adapter != adapter_luid {
            return Err("the target is on another adapter".to_owned());
        }
        let resources = Resources::create(device, context, target, client_cookie)
            .map_err(|e| format!("failed to allocate a matching four-slot consumer ring: {e}"))?;
        let resources = Arc::new(resources);
        let transport =
            vdcontrol::open(path).ok_or("unable to open the selected driver control endpoint")?;
        let capabilities = transport.query_frame_transport_capabilities();
        if !capabilities.is_ok()
            || capabilities.value.capabilities & FRAME_TRANSPORT_KEYED_MUTEX_RING == 0
            || capabilities.value.max_ring_slots != FRAME_RING_SLOTS
        {
            return Err("the driver doesn't support the ring".to_owned());
        }
        let get_value = |handle: &OwnedHandle| handle.as_raw_handle() as u64;
        let request = RegisterRequest {
            version: FRAME_WIRE_VERSION,
            size: size_of::<RegisterRequest>() as u32,
            lease_id: target.lease_id,
            display_id: target.display_id,
            display_generation: target.display_generation,
            client_cookie,
            owner: target.owner,
            adapter_luid,
            width: target.width,
            height: target.height,
            format: target.format,
            color_space: target.color_space,
            slot_count: FRAME_RING_SLOTS,
            metadata_bytes: size_of::<Metadata>() as u32,
            textures: std::array::from_fn(|slot| get_value(&resources.slots[slot].2)),
            metadata: get_value(&resources.metadata_mapping),
            event: get_value(&resources.event),
            ..RegisterRequest::new()
        };
        let expected = Ring {
            version: FRAME_WIRE_VERSION,
            size: size_of::<Ring>() as u32,
            client_cookie,
            display_generation: target.display_generation,
            ..Ring::new()
        };
        let cancel = ClearRequest {
            ring: expected,
            lease_id: target.lease_id,
            display_id: target.display_id,
            owner: target.owner,
            flags: 1,
            ..ClearRequest::new()
        };
        let endpoint = Endpoint {
            device: Arc::new(transport.into_handle()),
            is_stuck: Arc::default(),
        };
        let reply = endpoint.exchange(
            IOCTL_REGISTER,
            as_bytes(&request),
            size_of::<Ring>(),
            &resources,
            Some(cancel),
        );
        let ring = match &reply {
            Ok(bytes) => {
                let ring = unsafe { bytes.as_ptr().cast::<Ring>().read_unaligned() };
                let named = Ring {
                    ring_generation: ring.ring_generation,
                    ..expected
                };
                (ring.ring_generation != 0 && as_bytes(&named) == bytes.as_slice())
                    .then_some(ring)
                    .ok_or(ERROR_INVALID_DATA.0)
            }
            Err(error) => Err(*error),
        };
        let ring = match ring {
            Ok(ring) => ring,
            Err(error) => {
                // After a timeout this does nothing: the stuck request's thread clears the ring
                let _ = endpoint.exchange(IOCTL_CLEAR, as_bytes(&cancel), 0, &resources, None);
                return Err(format!("registration failed (error={error})"));
            }
        };
        let mut session = Self {
            endpoint,
            active: Some(Active {
                resources,
                ring,
                clear: ClearRequest {
                    ring,
                    flags: 0,
                    ..cancel
                },
            }),
            last_sequence: 0,
            first_qpc: None,
        };
        // Registration isn't readiness
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match session.next(100) {
                (Status::Frame, qpc) if Instant::now() < deadline => {
                    session.first_qpc = Some(qpc);
                    return Ok(session);
                }
                (Status::Lost, _) => break,
                _ => sleep(Duration::from_millis(1)),
            }
        }
        Err("the producer did not deliver a valid first frame".to_owned())
    }

    fn stop(&mut self) {
        if let Some(active) = self.active.take() {
            let clear = as_bytes(&active.clear);
            let _ = self
                .endpoint
                .exchange(IOCTL_CLEAR, clear, 0, &active.resources, None);
        }
    }

    fn next(&mut self, timeout_ms: u32) -> (Status, u64) {
        let Some(active) = &self.active else {
            return (Status::Lost, 0);
        };
        match active.take_newest(self.last_sequence, timeout_ms.min(100)) {
            Ok(Some(slot)) => {
                self.last_sequence = slot.sequence;
                (Status::Frame, slot.acquired_qpc)
            }
            Ok(None) => (Status::NoFrame, 0),
            Err(()) => {
                self.stop();
                (Status::Lost, 0)
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Active {
    /// Copies the newest frame after `last_sequence`, if any, and returns the read slots
    fn take_newest(&self, last_sequence: u64, timeout_ms: u32) -> Result<Option<SlotMetadata>, ()> {
        let resources = &*self.resources;
        let wait = unsafe { WaitForSingleObject(borrow(&resources.event), timeout_ms) };
        if wait != WAIT_OBJECT_0 && wait != WAIT_TIMEOUT {
            return Err(());
        }
        let mut newest: Option<(usize, SlotMetadata)> = None;
        let mut failed = false;
        for slot in 0..SLOTS {
            let result = acquire_mutex(&resources.slots[slot].1, 1, 0);
            if result == HRESULT(WAIT_TIMEOUT.0 as i32) {
                continue;
            }
            if result != S_OK {
                failed = true;
                break;
            }
            fence(Ordering::SeqCst);
            let metadata = unsafe {
                ptr::addr_of!((*resources.metadata.0).slots)
                    .cast::<SlotMetadata>()
                    .add(slot)
                    .read_volatile()
            };
            let valid = metadata.client_cookie == self.ring.client_cookie
                && metadata.display_generation == self.ring.display_generation
                && metadata.ring_generation == self.ring.ring_generation
                && ![0, u64::MAX].contains(&metadata.sequence)
                && metadata.acquired_qpc != 0
                && metadata.reserved == 0;
            let newer = metadata.sequence > newest.map_or(last_sequence, |(_, m)| m.sequence);
            let released = if valid && newer {
                newest
                    .replace((slot, metadata))
                    .is_none_or(|(older, _)| resources.release(older))
            } else {
                resources.release(slot)
            };
            if !valid || !released {
                failed = true;
                break;
            }
        }
        let Some((slot, metadata)) = newest else {
            return if failed { Err(()) } else { Ok(None) };
        };
        if failed {
            resources.release(slot);
            return Err(());
        }
        // Submitted before the release, so the driver's next write comes after it
        unsafe {
            resources
                .context
                .CopyResource(&resources.copy, &resources.slots[slot].0);
            resources.context.Flush();
        }
        let copied = unsafe { resources.device.GetDeviceRemovedReason() }.is_ok();
        if !resources.release(slot) || !copied {
            return Err(());
        }
        Ok(Some(metadata))
    }
}

/// Null when it can't start, first frame included. The path is NUL-terminated.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_frame_push_start(
    device: *mut c_void,
    context: *mut c_void,
    target: *const FramePushTarget,
    path: *const u16,
) -> *mut Session {
    let (Some(device), Some(context)) = (unsafe {
        (
            ID3D11Device::from_raw_borrowed(&device),
            ID3D11DeviceContext::from_raw_borrowed(&context),
        )
    }) else {
        return ptr::null_mut();
    };
    let target = unsafe { &*target };
    let path = PCWSTR(path);
    let path: Vec<u16> = unsafe { path.as_wide() }
        .iter()
        .copied()
        .chain([0])
        .collect();
    match Session::start(device, context, target, &path) {
        Ok(session) => {
            info!(
                "Frame-push capture adapter bound to display {} generation {} on {}x{}.",
                target.display_id, target.display_generation, target.width, target.height
            );
            Box::into_raw(Box::new(session))
        }
        Err(reason) => {
            debug!("Frame-push initialization rejected: {reason}; using WGC fallback.");
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_frame_push_free(session: *mut Session) {
    drop(unsafe { Box::from_raw(session) });
}

/// The texture, with a reference for the caller, holds the frame until the next call
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_frame_push_get_frame(
    session: &mut Session,
    timeout_ms: u32,
    texture: *mut *mut c_void,
    acquired_qpc: *mut u64,
) -> c_int {
    let (status, qpc) = match session.first_qpc.take() {
        Some(qpc) => (Status::Frame, qpc),
        None => session.next(timeout_ms),
    };
    if status == Status::Frame
        && let Some(active) = &session.active
    {
        unsafe {
            *texture = active.resources.copy.clone().into_raw();
            *acquired_qpc = qpc;
        }
    }
    status as c_int
}
