//! Encodes PyroWave on the GPU of the capture

use std::ffi::{CStr, c_char, c_void};
use std::sync::Arc;
use std::time::Instant;
use std::{ptr, slice};

use ash::{ext, khr, vk};
use log::{error, info};
use parking_lot::{Mutex, RwLock};

use super::pyrowave_hdr::SharedHdr;
use super::rtx_hdr::{self, Foreground};
use super::snapshot::SnapshotDevice;
use super::truehdr::Tuning;
use super::vulkan::{self, BGRA, Buffer, Gpu, Identity, Pipeline, Texture};
use super::{Content, LinuxImage, truehdr};
use crate::linux_capture::{Cursor, GammaLut};
use crate::pyrowave::budget::{Budget, get_max_frame_bytes};
use crate::pyrowave::codec;
use crate::pyrowave::framing::{
    PACKET_BOUNDARY, get_shard_payload, write_length_prefixed_frame, write_record_frame,
};
use crate::pyrowave::sys::{DeviceCreateInfo, GpuBuffers, ImageView};
use crate::video::backend::{
    Color, Colorspace, Image, PyrowaveEncoder, PyrowaveFrame, PyrowaveParams,
};

struct Instance {
    raw: ash::Instance,
    entry: &'static ash::Entry,
    info: &'static vk::InstanceCreateInfo<'static>,
}

/// Never destroyed, as drivers can hang in that. Created when it's first needed.
static INSTANCE: Mutex<Option<&'static Instance>> = Mutex::new(None);

/// PyroWave loads the functions of all devices again for a new one
static LOADER: RwLock<()> = RwLock::new(());

fn get_instance() -> Result<&'static Instance, String> {
    let mut instance = INSTANCE.lock();
    if let Some(instance) = *instance {
        return Ok(instance);
    }
    let entry = vulkan::get_entry().ok_or("Vulkan loader unavailable")?;
    let app: &vk::ApplicationInfo = Box::leak(Box::new(
        vk::ApplicationInfo::default()
            .api_version(vk::API_VERSION_1_3)
            .application_name(c"Vibeshine PyroWave"),
    ));
    let info: &vk::InstanceCreateInfo = Box::leak(Box::new(
        vk::InstanceCreateInfo::default().application_info(app),
    ));
    let raw = unsafe { entry.create_instance(info, None) }
        .map_err(|e| format!("Vulkan instance creation failed: {e}"))?;
    Ok(*instance.insert(Box::leak(Box::new(Instance { raw, entry, info }))))
}

/// What a device was created with, which PyroWave reads as long as it uses that
struct DeviceInfo {
    raw: vk::DeviceCreateInfo<'static>,
    features: vk::PhysicalDeviceFeatures2<'static>,
    vulkan_11: vk::PhysicalDeviceVulkan11Features<'static>,
    vulkan_12: vk::PhysicalDeviceVulkan12Features<'static>,
    vulkan_13: vk::PhysicalDeviceVulkan13Features<'static>,
    priority: f32,
    queues: Vec<vk::DeviceQueueCreateInfo<'static>>,
    extensions: Vec<&'static CStr>,
    extension_names: Vec<*const c_char>,
}

unsafe impl Send for DeviceInfo {}

impl DeviceInfo {
    /// Also tells the queue family to encode with
    unsafe fn new(
        instance: &ash::Instance,
        device: vk::PhysicalDevice,
    ) -> Result<(Box<Self>, u32), String> {
        const EXTENSIONS: [&CStr; 5] = [
            ext::queue_family_foreign::NAME,
            ext::external_memory_dma_buf::NAME,
            ext::image_drm_format_modifier::NAME,
            khr::external_memory_fd::NAME,
            khr::external_semaphore_fd::NAME,
        ];
        let available = unsafe { instance.enumerate_device_extension_properties(device) }
            .map_err(|e| format!("reading the Vulkan extensions failed: {e}"))?;
        let extensions: Vec<_> = (EXTENSIONS.into_iter())
            .filter(|name| {
                (available.iter()).any(|extension| extension.extension_name_as_c_str() == Ok(name))
            })
            .collect();
        if !extensions.contains(&ext::queue_family_foreign::NAME) {
            return Err("the GPU can't share images with the compositor".into());
        }

        let families = unsafe { instance.get_physical_device_queue_family_properties(device) };
        let find = |required: vk::QueueFlags, ignored: vk::QueueFlags| {
            (families.iter())
                .position(|family| {
                    family.queue_count > 0
                        && family.queue_flags.contains(required)
                        && !family.queue_flags.intersects(ignored)
                })
                .map(|index| index as u32)
        };
        let compute = vk::QueueFlags::COMPUTE;
        let graphics = vk::QueueFlags::GRAPHICS;
        let main = find(graphics | compute, vk::QueueFlags::empty())
            .ok_or("the GPU has no graphics queue")?;
        // It stays clear of the games that keep the graphics queue busy
        let family = find(compute, graphics).unwrap_or(main);

        let mut info = Box::new(Self {
            raw: vk::DeviceCreateInfo::default(),
            features: vk::PhysicalDeviceFeatures2::default(),
            vulkan_11: vk::PhysicalDeviceVulkan11Features::default(),
            vulkan_12: vk::PhysicalDeviceVulkan12Features::default(),
            vulkan_13: vk::PhysicalDeviceVulkan13Features::default(),
            priority: 0.5,
            queues: Vec::new(),
            extension_names: extensions.iter().map(|name| name.as_ptr()).collect(),
            extensions,
        });
        info.vulkan_12.p_next = (&raw mut info.vulkan_13).cast();
        info.vulkan_11.p_next = (&raw mut info.vulkan_12).cast();
        info.features.p_next = (&raw mut info.vulkan_11).cast();
        unsafe { instance.get_physical_device_features2(device, &mut info.features) };
        let supported = info.features.features;
        info.features.features = vk::PhysicalDeviceFeatures {
            shader_int16: supported.shader_int16,
            shader_int64: supported.shader_int64,
            shader_storage_image_extended_formats: supported.shader_storage_image_extended_formats,
            shader_storage_image_read_without_format: supported
                .shader_storage_image_read_without_format,
            shader_storage_image_write_without_format: supported
                .shader_storage_image_write_without_format,
            ..Default::default()
        };
        info.vulkan_11.multiview_geometry_shader = 0;
        info.vulkan_11.multiview_tessellation_shader = 0;
        info.vulkan_11.protected_memory = 0;
        info.vulkan_11.variable_pointers = 0;
        info.vulkan_11.variable_pointers_storage_buffer = 0;
        info.vulkan_12.buffer_device_address_capture_replay = 0;
        info.vulkan_12.buffer_device_address_multi_device = 0;
        info.vulkan_12.imageless_framebuffer = 0;
        info.vulkan_13
            .descriptor_binding_inline_uniform_block_update_after_bind = 0;
        info.vulkan_13.inline_uniform_block = 0;
        info.vulkan_13.private_data = 0;
        info.vulkan_13.robust_image_access = 0;

        let mut used = vec![main];
        used.extend(Some(family).filter(|family| *family != main));
        info.queues = (used.into_iter())
            .map(|family| {
                let mut queue = vk::DeviceQueueCreateInfo::default().queue_family_index(family);
                queue.queue_count = 1;
                queue.p_queue_priorities = &raw const info.priority;
                queue
            })
            .collect();
        info.raw.p_next = (&raw const info.features).cast();
        info.raw.queue_create_info_count = info.queues.len() as u32;
        info.raw.p_queue_create_infos = info.queues.as_ptr();
        info.raw.enabled_extension_count = info.extension_names.len() as u32;
        info.raw.pp_enabled_extension_names = info.extension_names.as_ptr();
        Ok((info, family))
    }
}

struct Device {
    /// Gone before the others
    codec: Option<codec::Device>,
    gpu: Arc<Gpu>,
    _info: Box<DeviceInfo>,
}

impl Device {
    /// On the GPU with this DRM node. `is_accepted` tells if it can be used.
    fn open(node: &str, is_accepted: impl Fn(&Identity) -> bool) -> Result<Self, String> {
        let number = vulkan::get_node_number(node)
            .ok_or_else(|| format!("capture render device is not a DRM node: {node}"))?;
        let instance = get_instance()?;
        let raw = &instance.raw;
        let physical = unsafe { raw.enumerate_physical_devices() }
            .map_err(|e| format!("no Vulkan devices: {e}"))?
            .into_iter()
            .find(|device| {
                let identity = unsafe { Identity::read(raw, *device) };
                identity.has_node(number) && is_accepted(&identity)
            })
            .ok_or("no compatible Vulkan GPU for capture device")?;
        unsafe { Self::create(instance, physical) }
    }

    unsafe fn create(
        instance: &'static Instance,
        physical: vk::PhysicalDevice,
    ) -> Result<Self, String> {
        let raw = &instance.raw;
        unsafe {
            let (info, family) = DeviceInfo::new(raw, physical)?;
            let device = raw
                .create_device(physical, &info.raw, None)
                .map_err(|e| format!("creating a Vulkan device failed: {e}"))?;
            let gpu = Gpu::new(
                raw.clone(),
                physical,
                device,
                family,
                &info.extensions,
                true,
            );
            let mut device = Self {
                codec: None,
                gpu: Arc::new(gpu),
                _info: info,
            };
            let codec_info = DeviceCreateInfo {
                get_instance_proc_addr: instance.entry.static_fn().get_instance_proc_addr,
                instance: raw.handle(),
                physical_device: physical,
                device: device.gpu.device.handle(),
                instance_create_info: instance.info,
                device_create_info: &device._info.raw,
                queues: ptr::null(),
                queue_count: 0,
                lock_queue: None,
                unlock_queue: None,
                context: ptr::null_mut::<c_void>(),
            };
            let _loader = LOADER.write();
            device.codec = Some(codec::Device::borrow(&codec_info)?);
            if let Some(codec) = &device.codec {
                codec.prefer_compute_queue();
            }
            Ok(device)
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _loader = LOADER.read();
        self.codec = None;
    }
}

/// Everything of a picture but its pixels
struct Picture<'a> {
    source: &'a Texture,
    offset: (i32, i32),
    size: (i32, i32),
    is_pq: bool,
    cursor: Option<&'a Cursor>,
    gamma: Option<&'a GammaLut>,
}

/// Of the shader
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Uniforms {
    matrix: [[f32; 4]; 3],
    crop: [i32; 4],
    cursor: [i32; 4],
    size: [i32; 2],
    is_subsampled: i32,
    is_y_inverted: i32,
    has_gamma: i32,
    transfer: i32,
    is_hdr: i32,
    rtx_hdr_stage: i32,
    white_nits: f32,
}

mod transfer {
    pub const NONE: i32 = 0;
    pub const SCRGB_TO_SDR: i32 = 1;
    pub const SCRGB_TO_PQ: i32 = 2;
    pub const SDR_TO_PQ: i32 = 3;
}

/// The descriptor sets
const FINAL: usize = 0;
const BEFORE_HDR: usize = 1;

/// More than any GPU needs between uniform buffers
const UNIFORM_STRIDE: usize = 256;

struct Core {
    encoder: Option<codec::Encoder>,
    hdr: Option<SharedHdr>,
    planes: [Texture; 3],
    /// With the serials of their pixels
    cursor: Option<(Texture, u64)>,
    gamma: Option<(Texture, u64)>,
    pipeline: Pipeline,
    uniforms: Buffer,
    /// Bound where the shader has buffers for RTX HDR
    unused: Buffer,
    pool: vk::CommandPool,
    commands: Vec<vk::CommandBuffer>,
    fence: vk::Fence,
    queue: vk::Queue,
    size: (i32, i32),
    is_yuv444: bool,
    color: Color,
    device: Device,
}

// It's used by one thread at a time
unsafe impl Send for Core {}

impl Core {
    fn new(
        device: Device,
        size: (i32, i32),
        is_yuv444: bool,
        color: Color,
        has_rtx_hdr: bool,
    ) -> Result<Self, String> {
        let (width, height) = size;
        if width <= 0 || height <= 0 || (!is_yuv444 && (width | height) & 1 != 0) {
            return Err("invalid output dimensions".into());
        }
        let gpu = &device.gpu;
        let encoder = {
            let _loader = LOADER.read();
            let codec = device.codec.as_ref().ok_or("no device")?;
            unsafe { codec::Encoder::create(codec, width, height, is_yuv444) }
                .map_err(|e| format!("GPU does not support the PyroWave encoder: {e}"))?
        };
        let create_plane = |divisor: u32| {
            let size = (width as u32 / divisor, height as u32 / divisor);
            Texture::new_storage(gpu, size, vk::Format::R16_UNORM)
        };
        let chroma_divisor = if is_yuv444 { 1 } else { 2 };
        let planes = [
            create_plane(1)?,
            create_plane(chroma_divisor)?,
            create_plane(chroma_divisor)?,
        ];
        let sampler = vk::DescriptorType::COMBINED_IMAGE_SAMPLER;
        let image = vk::DescriptorType::STORAGE_IMAGE;
        let buffer = vk::DescriptorType::STORAGE_BUFFER;
        let pipeline = Pipeline::new(
            gpu,
            include_bytes!(concat!(env!("OUT_DIR"), "/pyrowave.spv")),
            &[
                sampler,
                image,
                image,
                image,
                sampler,
                sampler,
                vk::DescriptorType::UNIFORM_BUFFER,
                buffer,
                buffer,
            ],
            0,
            2,
        )?;
        let uniforms = Buffer::new(
            gpu,
            2 * UNIFORM_STRIDE,
            vk::BufferUsageFlags::UNIFORM_BUFFER,
            Buffer::HOST,
            None,
        )?;
        let unused = Buffer::new(
            gpu,
            16,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            None,
        )?;
        let hdr = if has_rtx_hdr {
            if color.colorspace != Colorspace::Bt2020 || color.bit_depth < 10 {
                return Err("RTX HDR requires a 10-bit HDR stream".into());
            }
            Some(SharedHdr::new(gpu, size).ok_or("RTX HDR isn't available")?)
        } else {
            None
        };
        let queue = unsafe { gpu.device.get_device_queue(gpu.family, 0) };
        let mut core = Self {
            encoder: Some(encoder),
            hdr,
            planes,
            cursor: None,
            gamma: None,
            pipeline,
            uniforms,
            unused,
            pool: vk::CommandPool::null(),
            commands: Vec::new(),
            fence: vk::Fence::null(),
            queue,
            size,
            is_yuv444,
            color,
            device,
        };
        let gpu = &core.device.gpu;
        let describe = |e| format!("creating Vulkan command buffers failed: {e}");
        unsafe {
            let info = vk::CommandPoolCreateInfo::default()
                .queue_family_index(gpu.family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            core.pool = (gpu.device.create_command_pool(&info, None)).map_err(describe)?;
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(core.pool)
                .command_buffer_count(2);
            core.commands = (gpu.device.allocate_command_buffers(&info)).map_err(describe)?;
            let info = vk::FenceCreateInfo::default();
            core.fence = (gpu.device.create_fence(&info, None)).map_err(describe)?;
        }
        Ok(core)
    }

    fn begin(&self, commands: vk::CommandBuffer) -> Result<(), String> {
        let info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        unsafe { (self.device.gpu.device).begin_command_buffer(commands, &info) }
            .map_err(|e| format!("recording Vulkan commands failed: {e}"))
    }

    /// Waits for the semaphore to have the first value and gives it the second. None for the
    /// semaphore means to wait for the GPU here.
    fn submit(
        &self,
        commands: vk::CommandBuffer,
        semaphore: Option<vk::Semaphore>,
        waited: Option<u64>,
        signaled: Option<u64>,
    ) -> Result<(), String> {
        let describe = |e| format!("submitting Vulkan commands failed: {e}");
        let device = &self.device.gpu.device;
        let semaphore = semaphore.unwrap_or_default();
        let stage = vk::PipelineStageFlags::COMPUTE_SHADER;
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default();
        let mut info = vk::SubmitInfo::default().command_buffers(slice::from_ref(&commands));
        if let Some(value) = &waited {
            timeline = timeline.wait_semaphore_values(slice::from_ref(value));
            info = info
                .wait_semaphores(slice::from_ref(&semaphore))
                .wait_dst_stage_mask(slice::from_ref(&stage));
        }
        if let Some(value) = &signaled {
            timeline = timeline.signal_semaphore_values(slice::from_ref(value));
            info = info.signal_semaphores(slice::from_ref(&semaphore));
        }
        info = info.push_next(&mut timeline);
        unsafe {
            device.end_command_buffer(commands).map_err(describe)?;
            if signaled.is_some() {
                return (device.queue_submit(self.queue, &[info], vk::Fence::null()))
                    .map_err(describe);
            }
            device.reset_fences(&[self.fence]).map_err(describe)?;
            (device.queue_submit(self.queue, &[info], self.fence)).map_err(describe)?;
            (device.wait_for_fences(&[self.fence], true, u64::MAX))
                .map_err(|e| format!("waiting for the GPU failed: {e}"))
        }
    }

    fn load_cursor(&mut self, cursor: Option<&Cursor>) -> Result<(), String> {
        let serial = cursor.map_or(0, |cursor| cursor.serial);
        // The shader needs a texture also without a cursor
        if (self.cursor.as_ref()).is_none_or(|loaded| cursor.is_some() && loaded.1 != serial) {
            self.cursor = Some((Texture::upload_cursor(&self.device.gpu, cursor)?, serial));
        }
        Ok(())
    }

    fn load_gamma(&mut self, gamma: Option<&GammaLut>) -> Result<(), String> {
        let serial = gamma.map_or(0, |gamma| gamma.serial);
        if (self.gamma.as_ref()).is_none_or(|loaded| gamma.is_some() && loaded.1 != serial) {
            let entries = gamma.map_or(&[[0; 3]][..], |gamma| &gamma.entries);
            let values: Vec<u8> = (entries.iter())
                .flat_map(|[red, green, blue]| [*red, *green, *blue, u16::MAX])
                .flat_map(u16::to_ne_bytes)
                .collect();
            let size = (entries.len() as u32, 1);
            let format = (
                vk::Format::R16G16B16A16_UNORM,
                vk::ComponentMapping::default(),
            );
            let texture = Texture::upload(&self.device.gpu, &values, size, values.len(), format)?;
            self.gamma = Some((texture, serial));
        }
        Ok(())
    }

    fn get_uniforms(&self, picture: &Picture, sdr_white_nits: f32) -> Uniforms {
        let is_hdr = self.color.colorspace == Colorspace::Bt2020;
        let is_linear = picture.source.format == vk::Format::R16G16B16A16_SFLOAT;
        // HDR pixels are PQ even in buffers with 8 bits, and SDR ones can have more. So other
        // formats keep what they have.
        let is_eight_bit = matches!(
            picture.source.format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
        );
        let transfer = if self.hdr.is_some() {
            transfer::SDR_TO_PQ
        } else if is_linear {
            if is_hdr {
                transfer::SCRGB_TO_PQ
            } else {
                transfer::SCRGB_TO_SDR
            }
        } else if is_hdr && !picture.is_pq && is_eight_bit {
            transfer::SDR_TO_PQ
        } else {
            transfer::NONE
        };
        let scale = |x: i32, y: i32| {
            [
                x * self.size.0 / picture.size.0,
                y * self.size.1 / picture.size.1,
            ]
        };
        let cursor = picture.cursor.map_or([0; 4], |cursor| {
            let [x, y] = scale(cursor.x - picture.offset.0, cursor.y - picture.offset.1);
            let [width, height] = scale(cursor.width as i32, cursor.height as i32);
            [x, y, width, height]
        });
        Uniforms {
            matrix: self.color.get_matrix(true),
            crop: [
                picture.offset.0,
                picture.offset.1,
                picture.size.0,
                picture.size.1,
            ],
            cursor,
            size: [self.size.0, self.size.1],
            is_subsampled: (!self.is_yuv444).into(),
            is_y_inverted: 0,
            has_gamma: picture.gamma.is_some().into(),
            transfer,
            is_hdr: is_hdr.into(),
            rtx_hdr_stage: 0,
            white_nits: sdr_white_nits,
        }
    }

    fn write_uniforms(&self, set: usize, uniforms: &Uniforms) -> Result<(), String> {
        let bytes =
            unsafe { slice::from_raw_parts(ptr::from_ref(uniforms).cast(), size_of::<Uniforms>()) };
        self.uniforms.write((set * UNIFORM_STRIDE) as u64, bytes)
    }

    unsafe fn bind(&self, set: usize, picture: &Picture) -> Result<(), String> {
        let (cursor, _) = self.cursor.as_ref().ok_or("no cursor")?;
        let (gamma, _) = self.gamma.as_ref().ok_or("no gamma ramps")?;
        let [input, output] = match &self.hdr {
            Some(hdr) => hdr.buffers.each_ref(),
            None => [&self.unused; 2],
        };
        let storage = vk::DescriptorType::STORAGE_BUFFER;
        let uniforms = (
            &self.uniforms,
            (set * UNIFORM_STRIDE) as u64,
            size_of::<Uniforms>() as u64,
        );
        let pipeline = &self.pipeline;
        unsafe {
            pipeline.bind_texture(set, 0, picture.source);
            for (binding, plane) in (1..).zip(&self.planes) {
                pipeline.bind_storage(set, binding, plane.view);
            }
            pipeline.bind_texture(set, 4, cursor);
            pipeline.bind_texture(set, 5, gamma);
            pipeline.bind_buffer(set, 6, vk::DescriptorType::UNIFORM_BUFFER, uniforms);
            pipeline.bind_buffer(set, 7, storage, (input, 0, vk::WHOLE_SIZE));
            pipeline.bind_buffer(set, 8, storage, (output, 0, vk::WHOLE_SIZE));
        }
        Ok(())
    }

    /// Moves the buffers of RTX HDR between the queue and CUDA
    unsafe fn record_hdr_transfer(&self, commands: vk::CommandBuffer, is_release: bool) {
        let Some(hdr) = &self.hdr else {
            return;
        };
        let accesses = [
            vk::AccessFlags2::SHADER_STORAGE_WRITE,
            vk::AccessFlags2::SHADER_STORAGE_READ,
        ];
        let family = self.device.gpu.family;
        let barriers = [0, 1].map(|id| {
            let barrier = vk::BufferMemoryBarrier2::default()
                .buffer(hdr.buffers[id].raw)
                .size(vk::WHOLE_SIZE);
            let stage = vk::PipelineStageFlags2::COMPUTE_SHADER;
            if is_release {
                barrier
                    .src_stage_mask(stage)
                    .src_access_mask(accesses[id])
                    .src_queue_family_index(family)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
            } else {
                barrier
                    .dst_stage_mask(stage)
                    .dst_access_mask(accesses[id])
                    .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                    .dst_queue_family_index(family)
            }
        });
        let info = vk::DependencyInfo::default().buffer_memory_barriers(&barriers);
        unsafe { (self.device.gpu.device).cmd_pipeline_barrier2(commands, &info) };
    }

    /// Encodes to what [`codec::Encoder::packetize`] returns. RTX HDR passes SDR through without
    /// a tuning.
    fn encode(
        &mut self,
        picture: &Picture,
        maximum_bytes: usize,
        sdr_white_nits: f32,
        tuning: Option<Tuning>,
    ) -> Result<(), String> {
        self.load_cursor(picture.cursor)?;
        self.load_gamma(picture.gamma)?;
        let size = (self.size.0 as u32, self.size.1 as u32);
        let mut uniforms = self.get_uniforms(picture, sdr_white_nits);
        let mut waited = None;
        let [mut commands, second] = self.commands[..] else {
            return Err("no Vulkan command buffers".into());
        };
        self.begin(commands)?;
        unsafe {
            picture.source.record_acquire(commands);
            for (texture, _) in [&self.cursor, &self.gamma].into_iter().flatten() {
                texture.record_acquire(commands);
            }
            self.bind(FINAL, picture)?;
            if let Some(tuning) = tuning {
                // Everything else is done in SDR before the effect
                self.write_uniforms(
                    BEFORE_HDR,
                    &Uniforms {
                        is_hdr: 0,
                        transfer: transfer::NONE,
                        rtx_hdr_stage: 1,
                        ..uniforms
                    },
                )?;
                uniforms.rtx_hdr_stage = 2;
                self.bind(BEFORE_HDR, picture)?;
                self.pipeline.record(commands, BEFORE_HDR, size);
                self.record_hdr_transfer(commands, true);
                let sync = self.hdr.as_mut().and_then(SharedHdr::start);
                let semaphore = sync.map(|(semaphore, ..)| semaphore);
                self.submit(commands, semaphore, None, sync.map(|(_, input, _)| input))?;
                waited = sync.map(|(semaphore, _, output)| (semaphore, output));
                (self.hdr.as_mut())
                    .and_then(|hdr| hdr.convert(tuning))
                    .ok_or("RTX HDR failed")?;
                commands = second;
                self.begin(commands)?;
                self.record_hdr_transfer(commands, false);
            }
            self.write_uniforms(FINAL, &uniforms)?;

            let device = &self.device.gpu.device;
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            let compute = vk::PipelineStageFlags2::COMPUTE_SHADER;
            let barriers = self.planes.each_ref().map(|plane| {
                vk::ImageMemoryBarrier2::default()
                    .image(plane.image)
                    .subresource_range(range)
                    .src_stage_mask(compute)
                    .dst_stage_mask(compute)
                    .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            });
            let info = vk::DependencyInfo::default().image_memory_barriers(&barriers);
            device.cmd_pipeline_barrier2(commands, &info);
            self.pipeline.record(commands, FINAL, size);
            let barrier = vk::MemoryBarrier2::default()
                .src_stage_mask(compute)
                .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                .dst_stage_mask(compute)
                .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ);
            let info = vk::DependencyInfo::default().memory_barriers(slice::from_ref(&barrier));
            device.cmd_pipeline_barrier2(commands, &info);

            let views = GpuBuffers {
                planes: self.planes.each_ref().map(|plane| ImageView {
                    image: plane.image,
                    width: plane.size.0,
                    height: plane.size.1,
                    image_format: plane.format,
                    view_format: plane.format,
                    mip_level: 0,
                    layer: 0,
                    aspect: vk::ImageAspectFlags::COLOR,
                    swizzle: vk::ComponentSwizzle::IDENTITY,
                    layout: vk::ImageLayout::GENERAL,
                }),
            };
            {
                let _loader = LOADER.read();
                let codec = self.device.codec.as_ref().ok_or("no device")?;
                let encoder = self.encoder.as_mut().ok_or("no encoder")?;
                encoder.record(codec, commands, &views, maximum_bytes)?;
            }
            picture.source.record_release(commands);
        }
        let (semaphore, value) = waited.unzip();
        self.submit(commands, semaphore, value, None)?;
        for (texture, _) in [&mut self.cursor, &mut self.gamma].into_iter().flatten() {
            texture.mark_copied();
        }
        let _loader = LOADER.read();
        let encoder = self.encoder.as_mut().ok_or("no encoder")?;
        encoder.load_bitstream()
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let device = &self.device.gpu.device;
        unsafe {
            let _ = device.device_wait_idle();
            {
                let _loader = LOADER.read();
                self.encoder = None;
            }
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.pool, None);
        }
    }
}

fn is_gpu(identity: &Identity) -> bool {
    identity.kind != vk::PhysicalDeviceType::CPU
}

/// The brightness of white in SDR
const DEFAULT_WHITE_NITS: f32 = 100.0;

pub struct PyrowaveConverter {
    params: PyrowaveParams,
    budget: Budget,
    node: String,
    /// Of the picture
    size: (i32, i32),
    offset: (i32, i32),
    is_pq: bool,
    /// Has the source until the GPU is done
    snapshots: SnapshotDevice,
    foreground: Option<Foreground>,
    /// Created for the first picture
    core: Option<Core>,
}

impl PyrowaveConverter {
    /// `node` is the GPU of the capture. Pictures in memory have the colors of the display.
    pub fn new(
        params: &PyrowaveParams,
        node: String,
        size: (i32, i32),
        offset: (i32, i32),
        is_pq: bool,
    ) -> Option<Self> {
        if params.has_rtx_hdr && !truehdr::IS_AVAILABLE {
            error!("PyroWave: RTX HDR is unavailable in this build");
            return None;
        }
        if params.has_rtx_hdr && is_pq {
            error!("PyroWave: RTX HDR requires an SDR capture source");
            return None;
        }
        let has_size = params.width > 0
            && params.height > 0
            && (params.is_yuv444 || (params.width | params.height) & 1 == 0);
        if !has_size {
            error!(
                "PyroWave: {}x{} can't be encoded",
                params.width, params.height
            );
            return None;
        }
        Some(Self {
            params: *params,
            budget: Budget::new(params)?,
            node,
            size,
            offset,
            is_pq,
            snapshots: SnapshotDevice::default(),
            foreground: params.has_rtx_hdr.then(Foreground::new),
            core: None,
        })
    }

    fn try_encode(
        &mut self,
        image: &LinuxImage,
        output: &mut Vec<u8>,
    ) -> Result<PyrowaveFrame, String> {
        output.clear();
        let maximum_bytes = self.budget.get_bytes();
        if maximum_bytes == 0 || matches!(image.content, Content::Empty) {
            return Ok(PyrowaveFrame::Skipped);
        }
        let params = &self.params;
        let core = match &mut self.core {
            Some(core) => core,
            None => {
                let device = Device::open(&self.node, |identity| {
                    const NVIDIA: u32 = 0x10de;
                    is_gpu(identity) && (!params.has_rtx_hdr || identity.vendor == NVIDIA)
                })?;
                let size = (params.width, params.height);
                let core = Core::new(
                    device,
                    size,
                    params.is_yuv444,
                    params.color,
                    params.has_rtx_hdr,
                )?;
                info!("PyroWave encoder ready (Linux Vulkan)");
                self.core.insert(core)
            }
        };
        let gpu = &core.device.gpu;
        let size = (self.size.0 as u32, self.size.1 as u32);
        let picture = Picture {
            source: &match &image.content {
                Content::Memory { data, row_pitch } => {
                    Texture::upload(gpu, data, size, *row_pitch, BGRA)?
                }
                Content::Surface(content) => {
                    let node = Some(&*self.node);
                    Texture::load(gpu, &content.surface, &mut self.snapshots, node, false)?
                }
                Content::Empty | Content::Cuda(_) => {
                    return Err("this capture isn't supported".into());
                }
            },
            offset: (0, 0),
            size: self.size,
            is_pq: self.is_pq,
            cursor: None,
            gamma: None,
        };
        let picture = match &image.content {
            Content::Surface(content) => Picture {
                offset: self.offset,
                is_pq: content.is_pq,
                cursor: content.cursor.as_ref(),
                gamma: Some(&*content.gamma).filter(|gamma| !gamma.entries.is_empty()),
                ..picture
            },
            _ => picture,
        };
        let (mut white_nits, mut tuning) = (DEFAULT_WHITE_NITS, None);
        if let Some(foreground) = &self.foreground {
            if picture.is_pq {
                return Err("RTX HDR requires an SDR capture source".into());
            }
            let settings = rtx_hdr::get_settings();
            white_nits = settings.sdr_white_nits;
            tuning =
                (settings.is_enabled && foreground.is_running_app()).then_some(settings.tuning);
        }
        core.encode(&picture, maximum_bytes, white_nits, tuning)
            .inspect_err(|_| {
                // The GPU can still use the picture
                let _ = unsafe { core.device.gpu.device.device_wait_idle() };
            })?;

        let _loader = LOADER.read();
        let encoder = core.encoder.as_mut().ok_or("no encoder")?;
        if params.is_length_prefixed {
            write_length_prefixed_frame(encoder.packetize(PACKET_BOUNDARY)?, output);
        } else {
            let mut packets = encoder.packetize(u32::MAX as usize)?;
            let (Some(packet), None) = (packets.next(), packets.next()) else {
                return Err("a frame of records has to be one packet".into());
            };
            let payload = get_shard_payload(params.packet_size);
            let frame = write_record_frame(packet, payload, maximum_bytes, output)
                .ok_or("the encoded frame isn't valid")?;
            return Ok(PyrowaveFrame::Encoded {
                critical_bytes: frame.critical_bytes,
            });
        }
        let has_critical_fec = params.critical_fec_percentage > 0;
        if output.len() > get_max_frame_bytes(params.packet_size, has_critical_fec) {
            output.clear();
            return Ok(PyrowaveFrame::Skipped);
        }
        Ok(PyrowaveFrame::Encoded { critical_bytes: 0 })
    }
}

impl PyrowaveEncoder for PyrowaveConverter {
    fn encode(&mut self, image: &Arc<dyn Image>, output: &mut Vec<u8>) -> PyrowaveFrame {
        let image: &dyn std::any::Any = &**image;
        (image.downcast_ref())
            .ok_or_else(|| "the image is of another capture".to_owned())
            .and_then(|image| self.try_encode(image, output))
            .unwrap_or_else(|e| {
                error!("PyroWave: {e}");
                PyrowaveFrame::Failed
            })
    }

    fn set_bitrate(&mut self, bitrate_kbps: i32) {
        self.budget.set_bitrate(bitrate_kbps);
    }

    fn start_frame(&mut self, at: Instant) {
        self.budget.start_frame(at);
    }
}

/// Encodes a frame, None if that works
pub fn find_problem() -> Option<String> {
    const SIZE: i32 = 128;
    if !super::sources::can_capture_without_cuda() {
        return Some(
            "CUDA-only NvFBC capture is not supported by PyroWave; use KMS or DMA-BUF capture"
                .into(),
        );
    }
    Device::open(&super::get_render_device(), is_gpu)
        .and_then(|device| encode_gray(device, SIZE))
        .err()
}

fn encode_gray(device: Device, size: i32) -> Result<(), String> {
    let color = Color {
        colorspace: Colorspace::Rec709,
        is_full_range: false,
        bit_depth: 8,
    };
    let row_pitch = size as usize * 4;
    let pixels = vec![128; row_pitch * size as usize];
    let extent = (size as u32, size as u32);
    let source = Texture::upload(&device.gpu, &pixels, extent, row_pitch, BGRA)?;
    let mut core = Core::new(device, (size, size), false, color, false)?;
    let picture = Picture {
        source: &source,
        offset: (0, 0),
        size: (size, size),
        is_pq: false,
        cursor: None,
        gamma: None,
    };
    core.encode(&picture, 65536, DEFAULT_WHITE_NITS, None)?;
    let _loader = LOADER.read();
    let encoder = core.encoder.as_mut().ok_or("no encoder")?;
    encoder.packetize(u32::MAX as usize).map(drop)
}
