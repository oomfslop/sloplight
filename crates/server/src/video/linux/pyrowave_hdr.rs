//! RTX HDR for pictures in Vulkan buffers, which CUDA imports

use std::ffi::c_void;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::{Arc, OnceLock};

use ash::{khr, vk};
use log::warn;

use super::cuda::{Primary, Stream, get_api};
use super::truehdr::{self, Effect, Tuning};
use super::vulkan::{Buffer, Gpu};
use crate::nvenc::{CUDA_MEMORY_DEVICE, CudaCopy, CudaExternal};

const OPAQUE_FD: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;

fn get_external_api() -> Option<&'static CudaExternal> {
    static API: OnceLock<Option<CudaExternal>> = OnceLock::new();
    API.get_or_init(CudaExternal::load).as_ref()
}

/// Memory of a Vulkan buffer
struct Import {
    api: &'static CudaExternal,
    primary: Arc<Primary>,
    memory: *mut c_void,
    pointer: u64,
}

impl Import {
    fn new(primary: &Arc<Primary>, gpu: &Gpu, buffer: &Buffer, size: usize) -> Option<Self> {
        #[repr(C)]
        struct HandleDescriptor {
            kind: u32,
            handle: Handle,
            size: u64,
            flags: u32,
            reserved: [u32; 16],
        }
        #[repr(C)]
        struct BufferDescriptor {
            offset: u64,
            size: u64,
            flags: u32,
            reserved: [u32; 16],
        }
        const HANDLE_OPAQUE_FD: u32 = 1;
        const DEDICATED: u32 = 1;

        let api = get_external_api()?;
        let device = khr::external_memory_fd::Device::new(&gpu.instance, &gpu.device);
        let info = vk::MemoryGetFdInfoKHR::default()
            .memory(buffer.memory)
            .handle_type(OPAQUE_FD);
        let fd = unsafe { device.get_memory_fd(&info) }
            .inspect_err(|e| log::error!("RTX HDR: cannot export GPU memory: {e}"))
            .ok()?;
        let mut import = Self {
            api,
            primary: primary.clone(),
            memory: ptr::null_mut(),
            pointer: 0,
        };
        let descriptor = HandleDescriptor {
            kind: HANDLE_OPAQUE_FD,
            handle: Handle([fd, 0, 0, 0]),
            size: buffer.allocated_size,
            flags: DEDICATED,
            reserved: [0; 16],
        };
        let result =
            unsafe { (api.import_memory)(&mut import.memory, (&raw const descriptor).cast()) };
        if result != 0 {
            close(fd);
        }
        primary.check(result, "RTX HDR: cannot import GPU memory")?;
        let descriptor = BufferDescriptor {
            offset: 0,
            size: size as u64,
            flags: 0,
            reserved: [0; 16],
        };
        let result = unsafe {
            (api.get_imported_pointer)(
                &mut import.pointer,
                import.memory,
                (&raw const descriptor).cast(),
            )
        };
        primary.check(result, "RTX HDR: cannot map GPU memory")?;
        Some(import)
    }
}

impl Drop for Import {
    fn drop(&mut self) {
        let Some(_entered) = self.primary.enter() else {
            return;
        };
        let primary = &self.primary;
        unsafe {
            if self.pointer != 0 {
                primary.check(
                    (primary.api.free)(self.pointer),
                    "RTX HDR: cannot unmap GPU memory",
                );
            }
            if !self.memory.is_null() {
                let result = (self.api.destroy_imported_memory)(self.memory);
                primary.check(result, "RTX HDR: cannot release GPU memory");
            }
        }
    }
}

/// A union of a file descriptor and pointers
#[repr(C, align(8))]
struct Handle([RawFd; 4]);

/// CUDA only takes over descriptors it imports
fn close(fd: RawFd) {
    unsafe { libc::close(fd) };
}

/// A timeline semaphore both APIs signal
struct Timeline {
    api: &'static CudaExternal,
    gpu: Arc<Gpu>,
    primary: Arc<Primary>,
    raw: vk::Semaphore,
    imported: *mut c_void,
}

impl Timeline {
    fn new(primary: &Arc<Primary>, gpu: &Arc<Gpu>) -> Option<Self> {
        #[repr(C)]
        struct Descriptor {
            kind: u32,
            handle: Handle,
            flags: u32,
            reserved: [u32; 16],
        }
        const _: () = assert!(size_of::<Descriptor>() == 96);
        const TIMELINE_FD: u32 = 9;
        const KIND: vk::ExternalSemaphoreHandleTypeFlags =
            vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD;

        let api = get_external_api()?;
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let mut export = vk::ExportSemaphoreCreateInfo::default().handle_types(KIND);
        let info = vk::SemaphoreCreateInfo::default()
            .push_next(&mut kind)
            .push_next(&mut export);
        let mut timeline = Self {
            api,
            gpu: gpu.clone(),
            primary: primary.clone(),
            raw: unsafe { gpu.device.create_semaphore(&info, None) }.ok()?,
            imported: ptr::null_mut(),
        };
        let device = khr::external_semaphore_fd::Device::new(&gpu.instance, &gpu.device);
        let info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(timeline.raw)
            .handle_type(KIND);
        let fd = unsafe { device.get_semaphore_fd(&info) }.ok()?;
        let descriptor = Descriptor {
            kind: TIMELINE_FD,
            handle: Handle([fd, 0, 0, 0]),
            flags: 0,
            reserved: [0; 16],
        };
        let result = unsafe {
            (api.import_semaphore)(&mut timeline.imported, (&raw const descriptor).cast())
        };
        if result != 0 {
            close(fd);
            return None;
        }
        Some(timeline)
    }
}

impl Drop for Timeline {
    fn drop(&mut self) {
        if !self.imported.is_null()
            && let Some(_entered) = self.primary.enter()
        {
            let result = unsafe { (self.api.destroy_imported_semaphore)(self.imported) };
            (self.primary).check(result, "RTX HDR: cannot release the semaphore");
        }
        unsafe { self.gpu.device.destroy_semaphore(self.raw, None) };
    }
}

pub struct SharedHdr {
    size: (i32, i32),
    /// Gone before the stream
    effect: Effect,
    stream: Stream,
    timeline: Option<Timeline>,
    value: u64,
    imports: [Import; 2],
    /// Packed RGBA8 for the effect, and its packed RGB10A2
    pub buffers: [Buffer; 2],
}

// The context is made current for every use
unsafe impl Send for SharedHdr {}

impl SharedHdr {
    pub fn new(gpu: &Arc<Gpu>, size: (i32, i32)) -> Option<Self> {
        let (api, external) = (get_api()?, get_external_api()?);
        let mut count = 0;
        super::cuda::check(
            api,
            unsafe { (api.count_devices)(&mut count) },
            "Couldn't count CUDA devices",
        )?;
        let device = (0..count).find_map(|index| {
            let (mut device, mut uuid) = (0, [0; 16]);
            let is_known = unsafe {
                (api.get_device)(&mut device, index) == 0
                    && (external.get_uuid)(&mut uuid, device) == 0
            };
            (is_known && uuid == gpu.identity.uuid).then_some(device)
        });
        let Some(device) = device else {
            log::error!("PyroWave RTX HDR requires an NVIDIA capture/encode GPU");
            return None;
        };
        let primary = Primary::retain(device)?;
        let _entered = primary.enter()?;
        let stream = truehdr::create_stream(&primary)?;
        let byte_size = size.0 as usize * size.1 as usize * 4;
        let create = || {
            Buffer::new(
                gpu,
                byte_size,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                Some(OPAQUE_FD),
            )
            .inspect_err(|e| log::error!("RTX HDR: {e}"))
            .ok()
        };
        let buffers = [create()?, create()?];
        let import = |buffer| Import::new(&primary, gpu, buffer, byte_size);
        let timeline = Timeline::new(&primary, gpu);
        if timeline.is_none() {
            warn!("RTX HDR: no shared semaphores, waiting on the CPU instead");
        }
        Some(Self {
            size,
            effect: Effect::new(&stream, size)?,
            stream,
            timeline,
            value: 0,
            imports: [import(&buffers[0])?, import(&buffers[1])?],
            buffers,
        })
    }

    /// The semaphore, and the values Vulkan signals for the next [`Self::convert`] and that it
    /// signals. None if Vulkan has to be done with the input before that, which then waits.
    pub fn start(&mut self) -> Option<(vk::Semaphore, u64, u64)> {
        let timeline = self.timeline.as_ref()?;
        self.value += 2;
        Some((timeline.raw, self.value - 1, self.value))
    }

    pub fn convert(&mut self, tuning: Tuning) -> Option<()> {
        /// CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS, and those to wait
        #[repr(C)]
        struct SemaphoreParams {
            value: u64,
            reserved: [u32; 16],
            flags: u32,
            reserved_later: [u32; 16],
        }
        let create_params = |value| SemaphoreParams {
            value,
            reserved: [0; 16],
            flags: 0,
            reserved_later: [0; 16],
        };

        let primary = &self.stream.primary;
        let _entered = primary.enter()?;
        if let Some(timeline) = &self.timeline {
            let params = create_params(self.value - 1);
            let result = unsafe {
                (timeline.api.wait_for_semaphores)(
                    &timeline.imported,
                    (&raw const params).cast(),
                    1,
                    self.stream.raw,
                )
            };
            primary.check(result, "RTX HDR: cannot wait for the picture")?;
        }
        let mut source = CudaCopy::new();
        source.source_type = CUDA_MEMORY_DEVICE;
        source.source_device = self.imports[0].pointer;
        source.source_pitch = self.size.0 as usize * 4;
        self.effect
            .convert(source, self.imports[1].pointer, tuning)?;
        let Some(timeline) = &self.timeline else {
            return self.stream.synchronize().then_some(());
        };
        let params = create_params(self.value);
        let result = unsafe {
            (timeline.api.signal_semaphores)(
                &timeline.imported,
                (&raw const params).cast(),
                1,
                self.stream.raw,
            )
        };
        primary.check(result, "RTX HDR: cannot signal the picture")
    }
}

impl Drop for SharedHdr {
    fn drop(&mut self) {
        if let Some(_entered) = self.stream.primary.enter() {
            self.stream.synchronize();
        }
    }
}
