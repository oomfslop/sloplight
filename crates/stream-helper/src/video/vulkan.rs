//! A Vulkan renderer for what VA-API, Vulkan Video and software decoders output

use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, MutexGuard};

use ash::{khr, vk};
use ash::vk::Handle;
use ffmpeg_sys_next::*;
use moonlight_common::*;
use sdl3_sys::everything::*;

use super::color::*;
use super::{DecoderParams, Frame, InitFailure, Renderer, RendererType, get_env_override, push_render_device_reset, scale_to_window};
#[cfg(target_os = "linux")]
use super::read_back_frame;
use crate::overlay::{self, OverlayType};
use crate::session::get_sdl_error;

type Result<T> = std::result::Result<T, vk::Result>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameSource {
    #[cfg(target_os = "linux")]
    Vaapi,
    VulkanVideo,
    #[cfg(target_os = "linux")]
    Software,
}

impl FrameSource {
    pub fn get_renderer_type(self) -> RendererType {
        match self {
            #[cfg(target_os = "linux")]
            FrameSource::Vaapi => RendererType::Vaapi,
            FrameSource::VulkanVideo => RendererType::VulkanVideo,
            #[cfg(target_os = "linux")]
            FrameSource::Software => RendererType::Vulkan,
        }
    }

    fn is_software(self) -> bool {
        #[cfg(target_os = "linux")]
        return self == FrameSource::Software;
        #[cfg(not(target_os = "linux"))]
        return false;
    }
}

const FLAG_PQ_OUTPUT: u32 = 1;
const FLAG_TONE_MAP: u32 = 2;
const SHADER_BINDINGS: u32 = 4;

/// `Constants` in the shader
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Constants {
    rect: [f32; 4],
    uv_scale: [f32; 2],
    chroma_offset: [f32; 2],
    chroma_uv_max: [f32; 2],
    sample_scale: f32,
    channels: u32,
    csc: [[f32; 4]; 3],
    flags: u32,
    source_peak: f32,
    padding: [u32; 2],
}

struct Plane {
    format: vk::Format,
    bytes_per_pixel: i32,
    shift_w: i32,
    shift_h: i32,
}

struct PlaneLayout {
    planes: Vec<Plane>,
    /// See the shader's constants
    channels: u32,
    sample_scale: f32,
}

fn get_plane_layout(format: AVPixelFormat) -> Option<PlaneLayout> {
    let packed = |format, [y, u, v]: [u32; 3]| PlaneLayout {
        planes: vec![Plane { format, bytes_per_pixel: 4, shift_w: 0, shift_h: 0 }],
        channels: y | u << 8 | v << 16,
        sample_scale: 1.0,
    };
    match format {
        AVPixelFormat::AV_PIX_FMT_VUYX => return Some(packed(vk::Format::R8G8B8A8_UNORM, [2, 1, 0])),
        AVPixelFormat::AV_PIX_FMT_XV30LE => return Some(packed(vk::Format::A2R10G10B10_UNORM_PACK32, [1, 2, 0])),
        _ => {}
    }
    let desc = unsafe { av_pix_fmt_desc_get(format).as_ref() }?;
    let count = unsafe { av_pix_fmt_count_planes(format) };
    if desc.flags & AV_PIX_FMT_FLAG_HWACCEL as u64 != 0 || !(2..=3).contains(&count) {
        return None;
    }
    let bytes = if desc.comp[0].depth > 8 { 2 } else { 1 };
    let planes = (0..count)
        .map(|plane| {
            let channels = desc.comp[..3].iter().filter(|c| c.plane == plane).count() as i32;
            let format = match (channels, bytes) {
                (1, 1) => vk::Format::R8_UNORM,
                (1, _) => vk::Format::R16_UNORM,
                (_, 1) => vk::Format::R8G8_UNORM,
                _ => vk::Format::R16G16_UNORM,
            };
            let (shift_w, shift_h) = if plane == 0 { (0, 0) } else { (desc.log2_chroma_w as i32, desc.log2_chroma_h as i32) };
            Plane { format, bytes_per_pixel: channels * bytes, shift_w, shift_h }
        })
        .collect();
    let channels = (0..3).map(|i| ((desc.comp[i].plane * 4 + desc.comp[i].offset / bytes) as u32) << (i * 8)).sum();
    let depth_max = ((1u32 << desc.comp[0].depth) - 1) << desc.comp[0].shift;
    Some(PlaneLayout { planes, channels, sample_scale: ((1u32 << (bytes * 8)) - 1) as f32 / depth_max as f32 })
}

/// An FFmpeg device and the parts of it that we use
struct Gpu {
    hw_device: *mut AVBufferRef,
    instance: ash::Instance,
    surface_functions: khr::surface::Instance,
    physical_device: vk::PhysicalDevice,
    name: String,
    device: ash::Device,
    swapchain_functions: khr::swapchain::Device,
    hdr_metadata_functions: Option<ash::ext::hdr_metadata::Device>,
    queue_family: u32,
    queue: vk::Queue,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe { av_buffer_unref(&mut self.hw_device) };
    }
}

struct QueueLock<'a>(&'a Gpu);

impl Drop for QueueLock<'_> {
    fn drop(&mut self) {
        let (ctx, hwctx) = self.0.get_contexts();
        if let Some(unlock) = hwctx.unlock_queue {
            unsafe { unlock(ctx, self.0.queue_family, 0) };
        }
    }
}

fn get_device_context(hw_device: *mut AVBufferRef) -> (*mut AVHWDeviceContext, &'static AVVulkanDeviceContext) {
    unsafe {
        let ctx = (*hw_device).data.cast::<AVHWDeviceContext>();
        (ctx, &*(*ctx).hwctx.cast())
    }
}

/// Opens a device by its index, the one `derive_from` decodes on, or FFmpeg's choice
fn open_hw_device(index: Option<usize>, derive_from: *mut AVBufferRef) -> Option<*mut AVBufferRef> {
    let mut count = 0;
    let extensions = unsafe { SDL_Vulkan_GetInstanceExtensions(&mut count) };
    if extensions.is_null() {
        error!("SDL_Vulkan_GetInstanceExtensions() failed: {}", get_sdl_error());
        return None;
    }
    let mut extensions: Vec<_> = (0..count as usize).map(|i| unsafe { CStr::from_ptr(*extensions.add(i)) }.to_string_lossy()).collect();
    extensions.push("VK_EXT_swapchain_colorspace".into());
    let extensions = CString::new(extensions.join("+")).unwrap();
    let index = index.map(|i| CString::new(i.to_string()).unwrap());
    let mut hw_device = null_mut();
    let err = unsafe {
        let mut options = null_mut();
        av_dict_set(&mut options, c"instance_extensions".as_ptr(), extensions.as_ptr(), 0);
        av_dict_set(&mut options, c"device_extensions".as_ptr(), c"VK_KHR_swapchain+VK_EXT_hdr_metadata".as_ptr(), 0);
        let kind = AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN;
        let err = if derive_from.is_null() {
            av_hwdevice_ctx_create(&mut hw_device, kind, index.as_ref().map_or(null(), |i| i.as_ptr()), options, 0)
        } else {
            av_hwdevice_ctx_create_derived_opts(&mut hw_device, kind, derive_from, options, 0)
        };
        av_dict_free(&mut options);
        err
    };
    if err < 0 {
        warn!("Opening a Vulkan device failed: {err}");
        return None;
    }
    Some(hw_device)
}

fn get_decode_extension(video_format: i32) -> &'static CStr {
    if video_format & VIDEO_FORMAT_MASK_H264 != 0 {
        c"VK_KHR_video_decode_h264"
    } else if video_format & VIDEO_FORMAT_MASK_H265 != 0 {
        c"VK_KHR_video_decode_h265"
    } else {
        c"VK_KHR_video_decode_av1"
    }
}

fn get_loader() -> Option<ash::StaticFn> {
    let get_instance_proc_addr = unsafe { SDL_Vulkan_GetVkGetInstanceProcAddr() }?;
    // SAFETY: both are PFN_vkGetInstanceProcAddr
    Some(ash::StaticFn { get_instance_proc_addr: unsafe { std::mem::transmute(get_instance_proc_addr) } })
}

fn get_graphics_queue_family(instance: &ash::Instance, device: vk::PhysicalDevice) -> Option<u32> {
    let families = unsafe { instance.get_physical_device_queue_family_properties(device) };
    (0..families.len() as u32).find(|&i| {
        families[i as usize].queue_flags.contains(vk::QueueFlags::GRAPHICS)
            && unsafe { SDL_Vulkan_GetPresentationSupport(instance.handle().as_raw() as _, device.as_raw() as _, i) }
    })
}

fn is_device_suitable(instance: &ash::Instance, device: vk::PhysicalDevice, source: FrameSource, video_format: i32) -> bool {
    let properties = unsafe { instance.get_physical_device_properties(device) };
    let name = properties.device_name_as_c_str().unwrap_or_default().to_string_lossy();
    if properties.api_version < vk::API_VERSION_1_3 {
        warn!("Vulkan device '{name}' does not meet minimum Vulkan version");
        return false;
    }
    if get_graphics_queue_family(instance, device).is_none() {
        warn!("Vulkan device '{name}' does not support presenting on window surface");
        return false;
    }
    if source == FrameSource::VulkanVideo {
        let extension = get_decode_extension(video_format);
        let extensions = unsafe { instance.enumerate_device_extension_properties(device) }.unwrap_or_default();
        if !extensions.iter().any(|e| e.extension_name_as_c_str() == Ok(extension)) {
            warn!("Vulkan device '{name}' does not support {}", extension.to_string_lossy());
            return false;
        }
        // Intel's Windows drivers seem to have interoperability issues as of FFmpeg 7.0.1
        // when using Vulkan Video decoding.
        if cfg!(windows) && properties.vendor_id == 0x8086 && get_env_override("PLVK_ALLOW_INTEL").unwrap_or(0) == 0 {
            warn!("Skipping Intel GPU for Vulkan Video due to broken drivers");
            return false;
        }
    }
    true
}

/// The index of the GPU to use: the first one, which may be the user's preference,
/// then integrated ones, to save power and copies between GPUs
fn find_device(instance: &ash::Instance, source: FrameSource, video_format: i32) -> Option<usize> {
    let devices = unsafe { instance.enumerate_physical_devices() }.unwrap_or_default();
    let mut candidates: Vec<_> = devices
        .iter()
        .enumerate()
        .map(|(i, &device)| {
            let rank = match unsafe { instance.get_physical_device_properties(device) }.device_type {
                vk::PhysicalDeviceType::CPU => 4,
                _ if i == 0 => 0,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                vk::PhysicalDeviceType::DISCRETE_GPU => 2,
                _ => 3,
            };
            (rank, i, device)
        })
        .collect();
    candidates.sort_by_key(|&(rank, i, _)| (rank, i));
    candidates.into_iter().find(|&(_, _, device)| is_device_suitable(instance, device, source, video_format)).map(|(_, i, _)| i)
}

impl Gpu {
    /// Takes the device over
    fn new(hw_device: *mut AVBufferRef) -> Option<Gpu> {
        let (_, hwctx) = get_device_context(hw_device);
        let extensions: Vec<&CStr> =
            (0..hwctx.nb_enabled_dev_extensions as usize).map(|i| unsafe { CStr::from_ptr(*hwctx.enabled_dev_extensions.add(i)) }).collect();
        let loader = get_loader()?;
        let (instance, device) = unsafe {
            let instance = ash::Instance::load(&loader, vk::Instance::from_raw(hwctx.inst as u64));
            let device = ash::Device::load(instance.fp_v1_0(), vk::Device::from_raw(hwctx.act_dev as u64));
            (instance, device)
        };
        let physical_device = vk::PhysicalDevice::from_raw(hwctx.phys_dev as u64);
        let entry = unsafe { ash::Entry::from_static_fn(loader) };
        let properties = unsafe { instance.get_physical_device_properties(physical_device) };
        let mut gpu = Gpu {
            hw_device,
            surface_functions: khr::surface::Instance::new(&entry, &instance),
            physical_device,
            name: properties.device_name_as_c_str().unwrap_or_default().to_string_lossy().into_owned(),
            swapchain_functions: khr::swapchain::Device::new(&instance, &device),
            hdr_metadata_functions: extensions
                .contains(&ash::ext::hdr_metadata::NAME)
                .then(|| ash::ext::hdr_metadata::Device::new(&instance, &device)),
            queue_family: 0,
            queue: vk::Queue::null(),
            instance,
            device,
        };
        gpu.queue_family = get_graphics_queue_family(&gpu.instance, physical_device)?;
        // FFmpeg enables this extension along with its feature, and then creates every queue
        // with VK_DEVICE_QUEUE_CREATE_INTERNALLY_SYNCHRONIZED_BIT_KHR
        let queue_flags = if extensions.contains(&c"VK_KHR_internally_synchronized_queues") { 4 } else { 0 };
        let info = vk::DeviceQueueInfo2::default()
            .flags(vk::DeviceQueueCreateFlags::from_raw(queue_flags))
            .queue_family_index(gpu.queue_family);
        gpu.queue = unsafe { gpu.device.get_device_queue2(&info) };
        (!gpu.queue.is_null()).then_some(gpu)
    }

    fn open(source: FrameSource, video_format: i32) -> Option<Gpu> {
        let first = Gpu::new(open_hw_device(Some(0), null_mut()).or_else(|| open_hw_device(None, null_mut()))?);
        let chosen = match &first {
            Some(gpu) => find_device(&gpu.instance, source, video_format)?,
            // The first one can't present
            None => return Gpu::new(open_hw_device(None, null_mut())?).filter(|g| is_device_suitable(&g.instance, g.physical_device, source, video_format)),
        };
        let devices = unsafe { first.as_ref()?.instance.enumerate_physical_devices() }.ok()?;
        if devices[chosen] == first.as_ref()?.physical_device {
            return first;
        }
        drop(first);
        Gpu::new(open_hw_device(Some(chosen), null_mut())?)
    }

    fn get_contexts(&self) -> (*mut AVHWDeviceContext, &AVVulkanDeviceContext) {
        get_device_context(self.hw_device)
    }

    /// FFmpeg's decoder may use the same queue
    fn lock_queue(&self) -> QueueLock<'_> {
        let (ctx, hwctx) = self.get_contexts();
        if let Some(lock) = hwctx.lock_queue {
            unsafe { lock(ctx, self.queue_family, 0) };
        }
        QueueLock(self)
    }

    fn wait_idle(&self) {
        let _lock = self.lock_queue();
        let _ = unsafe { self.device.queue_wait_idle(self.queue) };
    }

    fn allocate(&self, requirements: vk::MemoryRequirements, flags: vk::MemoryPropertyFlags) -> Result<vk::DeviceMemory> {
        let memory = unsafe { self.instance.get_physical_device_memory_properties(self.physical_device) };
        let kind = (0..memory.memory_type_count)
            .find(|&i| requirements.memory_type_bits & (1 << i) != 0 && memory.memory_types[i as usize].property_flags.contains(flags))
            .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
        let info = vk::MemoryAllocateInfo::default().allocation_size(requirements.size).memory_type_index(kind);
        unsafe { self.device.allocate_memory(&info, None) }
    }

    fn create_view(&self, image: vk::Image, format: vk::Format, aspect: vk::ImageAspectFlags) -> Result<vk::ImageView> {
        let info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(get_subresource_range(aspect));
        unsafe { self.device.create_image_view(&info, None) }
    }

    fn create_semaphore(&self) -> Result<vk::Semaphore> {
        unsafe { self.device.create_semaphore(&Default::default(), None) }
    }
}

fn get_subresource_range(aspect: vk::ImageAspectFlags) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange { aspect_mask: aspect, level_count: 1, layer_count: 1, ..Default::default() }
}

/// What the CPU writes and the GPU copies to textures
struct StagingBuffer {
    gpu: Arc<Gpu>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    data: *mut u8,
    size: usize,
}

impl StagingBuffer {
    fn new(gpu: &Arc<Gpu>, size: usize) -> Result<StagingBuffer> {
        let mut staging =
            StagingBuffer { gpu: gpu.clone(), buffer: vk::Buffer::null(), memory: vk::DeviceMemory::null(), data: null_mut(), size };
        let info = vk::BufferCreateInfo::default().size(size as u64).usage(vk::BufferUsageFlags::TRANSFER_SRC);
        unsafe {
            staging.buffer = gpu.device.create_buffer(&info, None)?;
            let requirements = gpu.device.get_buffer_memory_requirements(staging.buffer);
            staging.memory = gpu.allocate(requirements, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)?;
            gpu.device.bind_buffer_memory(staging.buffer, staging.memory, 0)?;
            staging.data = gpu.device.map_memory(staging.memory, 0, vk::WHOLE_SIZE, Default::default())?.cast();
        }
        Ok(staging)
    }
}

impl Drop for StagingBuffer {
    fn drop(&mut self) {
        unsafe {
            self.gpu.device.destroy_buffer(self.buffer, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

struct Texture {
    gpu: Arc<Gpu>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
}

impl Texture {
    fn new(gpu: &Arc<Gpu>, format: vk::Format, width: u32, height: u32) -> Result<Texture> {
        let mut texture = Texture {
            gpu: gpu.clone(),
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            width,
            height,
        };
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST);
        unsafe {
            texture.image = gpu.device.create_image(&info, None)?;
            let requirements = gpu.device.get_image_memory_requirements(texture.image);
            texture.memory = gpu.allocate(requirements, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            gpu.device.bind_image_memory(texture.image, texture.memory, 0)?;
        }
        texture.view = gpu.create_view(texture.image, format, vk::ImageAspectFlags::COLOR)?;
        Ok(texture)
    }

    fn record_upload(&self, commands: vk::CommandBuffer, staging: vk::Buffer, offset: usize, row_length: u32) {
        let barrier = |from, to, src_access, dst_access| {
            vk::ImageMemoryBarrier::default()
                .image(self.image)
                .old_layout(from)
                .new_layout(to)
                .src_access_mask(src_access)
                .dst_access_mask(dst_access)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(get_subresource_range(vk::ImageAspectFlags::COLOR))
        };
        let region = vk::BufferImageCopy::default()
            .buffer_offset(offset as u64)
            .buffer_row_length(row_length)
            .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, layer_count: 1, ..Default::default() })
            .image_extent(vk::Extent3D { width: self.width, height: self.height, depth: 1 });
        let to_copy = barrier(
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        let to_sample = barrier(
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
        let device = &self.gpu.device;
        let (sample, copy) = (vk::PipelineStageFlags::FRAGMENT_SHADER, vk::PipelineStageFlags::TRANSFER);
        unsafe {
            device.cmd_pipeline_barrier(commands, sample, copy, Default::default(), &[], &[], &[to_copy]);
            device.cmd_copy_buffer_to_image(commands, staging, self.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
            device.cmd_pipeline_barrier(commands, copy, sample, Default::default(), &[], &[], &[to_sample]);
        }
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        unsafe {
            self.gpu.device.destroy_image_view(self.view, None);
            self.gpu.device.destroy_image(self.image, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

/// What doesn't depend on the window
struct Pipeline {
    gpu: Arc<Gpu>,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    descriptor_pool: vk::DescriptorPool,
    /// For the video, then for each overlay
    descriptor_sets: Vec<vk::DescriptorSet>,
    shader: vk::ShaderModule,
    command_pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    /// Signaled when the GPU is done with the last frame
    fence: vk::Fence,
}

impl Pipeline {
    fn new(gpu: &Arc<Gpu>) -> Result<Pipeline> {
        let device = &gpu.device;
        let mut pipeline = Pipeline {
            gpu: gpu.clone(),
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            descriptor_sets: Vec::new(),
            shader: vk::ShaderModule::null(),
            command_pool: vk::CommandPool::null(),
            commands: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
        };
        unsafe {
            let sampler = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
            pipeline.sampler = device.create_sampler(&sampler, None)?;
            let samplers = [pipeline.sampler];
            let bindings: [_; SHADER_BINDINGS as usize] = std::array::from_fn(|i| {
                let binding =
                    vk::DescriptorSetLayoutBinding::default().binding(i as u32).stage_flags(vk::ShaderStageFlags::FRAGMENT).descriptor_count(1);
                if i == 0 {
                    binding.descriptor_type(vk::DescriptorType::SAMPLER).immutable_samplers(&samplers)
                } else {
                    binding.descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                }
            });
            pipeline.set_layout =
                device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)?;

            let sets = 1 + OverlayType::ALL.len() as u32;
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: sets },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: sets * (SHADER_BINDINGS - 1) },
            ];
            pipeline.descriptor_pool =
                device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(sets).pool_sizes(&sizes), None)?;
            let layouts = vec![pipeline.set_layout; sets as usize];
            let info = vk::DescriptorSetAllocateInfo::default().descriptor_pool(pipeline.descriptor_pool).set_layouts(&layouts);
            pipeline.descriptor_sets = device.allocate_descriptor_sets(&info)?;

            let layouts = [pipeline.set_layout];
            let constants = [vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                offset: 0,
                size: size_of::<Constants>() as u32,
            }];
            let info = vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts).push_constant_ranges(&constants);
            pipeline.layout = device.create_pipeline_layout(&info, None)?;

            let code = ash::util::read_spv(&mut std::io::Cursor::new(include_bytes!(concat!(env!("OUT_DIR"), "/vulkan.spv")))).unwrap();
            pipeline.shader = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;

            let info = vk::CommandPoolCreateInfo::default()
                .queue_family_index(gpu.queue_family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            pipeline.command_pool = device.create_command_pool(&info, None)?;
            let info = vk::CommandBufferAllocateInfo::default().command_pool(pipeline.command_pool).command_buffer_count(1);
            pipeline.commands = device.allocate_command_buffers(&info)?[0];
            pipeline.fence = device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)?;
        }
        Ok(pipeline)
    }

    fn bind_planes(&self, set: usize, views: &[vk::ImageView]) {
        let images: [_; SHADER_BINDINGS as usize - 1] = std::array::from_fn(|i| {
            // The shader samples all of them, whether they are needed or not
            let view = *views.get(i).unwrap_or(&views[0]);
            [vk::DescriptorImageInfo::default().image_view(view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)]
        });
        let writes: Vec<_> = images
            .iter()
            .enumerate()
            .map(|(i, image)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(self.descriptor_sets[set])
                    .dst_binding(i as u32 + 1)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(image)
            })
            .collect();
        unsafe { self.gpu.device.update_descriptor_sets(&writes, &[]) };
    }

    fn record_quad(&self, pipeline: vk::Pipeline, set: usize, constants: &Constants) {
        let device = &self.gpu.device;
        // SAFETY: plain data without padding
        let bytes = unsafe { std::slice::from_raw_parts((&raw const *constants).cast::<u8>(), size_of::<Constants>()) };
        unsafe {
            device.cmd_bind_pipeline(self.commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
            let sets = [self.descriptor_sets[set]];
            device.cmd_bind_descriptor_sets(self.commands, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &sets, &[]);
            let stages = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
            device.cmd_push_constants(self.commands, self.layout, stages, 0, bytes);
            device.cmd_draw(self.commands, 4, 1, 0, 0);
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let device = &self.gpu.device;
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.command_pool, None);
            device.destroy_shader_module(self.shader, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
        }
    }
}

struct Surface {
    gpu: Arc<Gpu>,
    surface: vk::SurfaceKHR,
    present_mode: vk::PresentModeKHR,
    sdr_format: vk::SurfaceFormatKHR,
    hdr_format: Option<vk::SurfaceFormatKHR>,
}

impl Surface {
    fn new(gpu: &Arc<Gpu>, params: &DecoderParams) -> Result<Surface> {
        let mut surface = null_mut();
        let instance = gpu.instance.handle().as_raw() as _;
        if !unsafe { SDL_Vulkan_CreateSurface(params.window, instance, null(), &mut surface) } {
            error!("SDL_Vulkan_CreateSurface() failed: {}", get_sdl_error());
            return Err(vk::Result::ERROR_INITIALIZATION_FAILED);
        }
        let mut surface = Surface {
            gpu: gpu.clone(),
            surface: vk::SurfaceKHR::from_raw(surface as u64),
            present_mode: vk::PresentModeKHR::FIFO,
            sdr_format: Default::default(),
            hdr_format: None,
        };
        let functions = &gpu.surface_functions;
        let formats = unsafe { functions.get_physical_device_surface_formats(gpu.physical_device, surface.surface) }?;
        let find_format = |color_space, options: &[vk::Format]| {
            options.iter().find_map(|&format| formats.iter().copied().find(|f| f.color_space == color_space && f.format == format))
        };
        surface.sdr_format =
            find_format(vk::ColorSpaceKHR::SRGB_NONLINEAR, &[vk::Format::B8G8R8A8_UNORM, vk::Format::R8G8B8A8_UNORM]).ok_or_else(|| {
                error!("No suitable surface format");
                vk::Result::ERROR_FORMAT_NOT_SUPPORTED
            })?;
        surface.hdr_format = find_format(
            vk::ColorSpaceKHR::HDR10_ST2084_EXT,
            &[vk::Format::A2B10G10R10_UNORM_PACK32, vk::Format::A2R10G10B10_UNORM_PACK32, vk::Format::R16G16B16A16_SFLOAT],
        );
        // FIFO mode improves frame pacing compared with Mailbox
        if !params.enable_vsync {
            let modes = unsafe { functions.get_physical_device_surface_present_modes(gpu.physical_device, surface.surface) }?;
            // FIFO Relaxed can tear if the frame is running late. Mailbox at least provides non-blocking behavior.
            let preference = [vk::PresentModeKHR::IMMEDIATE, vk::PresentModeKHR::FIFO_RELAXED, vk::PresentModeKHR::MAILBOX];
            surface.present_mode = preference.into_iter().find(|mode| modes.contains(mode)).unwrap_or(vk::PresentModeKHR::FIFO);
            info!("Using {:?} present mode with V-Sync disabled", surface.present_mode);
        }
        Ok(surface)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe { self.gpu.surface_functions.destroy_surface(self.surface, None) };
    }
}

struct SwapchainImage {
    view: vk::ImageView,
    framebuffer: vk::Framebuffer,
    rendered: vk::Semaphore,
}

struct Swapchain {
    gpu: Arc<Gpu>,
    swapchain: vk::SwapchainKHR,
    width: u32,
    height: u32,
    is_hdr: bool,
    render_pass: vk::RenderPass,
    video_pipeline: vk::Pipeline,
    overlay_pipeline: vk::Pipeline,
    images: Vec<SwapchainImage>,
    acquired: vk::Semaphore,
}

impl Swapchain {
    fn new(surface: &Surface, pipeline: &Pipeline, (width, height): (u32, u32), is_hdr: bool, old: Option<&Swapchain>) -> Result<Swapchain> {
        let gpu = &surface.gpu;
        let format = surface.hdr_format.filter(|_| is_hdr).unwrap_or(surface.sdr_format);
        let capabilities = unsafe { gpu.surface_functions.get_physical_device_surface_capabilities(gpu.physical_device, surface.surface) }?;
        let (min, max) = (capabilities.min_image_extent, capabilities.max_image_extent);
        let extent = vk::Extent2D {
            width: width.clamp(min.width.max(1), max.width.max(1)),
            height: height.clamp(min.height.max(1), max.height.max(1)),
        };
        let alpha = [vk::CompositeAlphaFlagsKHR::OPAQUE, vk::CompositeAlphaFlagsKHR::INHERIT]
            .into_iter()
            .find(|&a| capabilities.supported_composite_alpha.contains(a))
            .unwrap_or(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED);
        let max_images = if capabilities.max_image_count == 0 { u32::MAX } else { capabilities.max_image_count };
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface.surface)
            // Double-buffered if possible, for the lowest display latency
            .min_image_count(capabilities.min_image_count.max(2).min(max_images))
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .pre_transform(capabilities.current_transform)
            .composite_alpha(alpha)
            .present_mode(surface.present_mode)
            .clipped(true)
            .old_swapchain(old.map_or(vk::SwapchainKHR::null(), |s| s.swapchain));
        let mut swapchain = Swapchain {
            gpu: gpu.clone(),
            swapchain: vk::SwapchainKHR::null(),
            width: extent.width,
            height: extent.height,
            is_hdr,
            render_pass: vk::RenderPass::null(),
            video_pipeline: vk::Pipeline::null(),
            overlay_pipeline: vk::Pipeline::null(),
            images: Vec::new(),
            acquired: gpu.create_semaphore()?,
        };
        swapchain.swapchain = unsafe { gpu.swapchain_functions.create_swapchain(&info, None) }?;
        swapchain.create_pipelines(pipeline, format.format)?;
        for image in unsafe { gpu.swapchain_functions.get_swapchain_images(swapchain.swapchain) }? {
            swapchain.images.push(SwapchainImage {
                view: gpu.create_view(image, format.format, vk::ImageAspectFlags::COLOR)?,
                framebuffer: vk::Framebuffer::null(),
                rendered: gpu.create_semaphore()?,
            });
            let image = swapchain.images.last_mut().unwrap();
            let attachments = [image.view];
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(swapchain.render_pass)
                .attachments(&attachments)
                .width(extent.width)
                .height(extent.height)
                .layers(1);
            image.framebuffer = unsafe { gpu.device.create_framebuffer(&info, None) }?;
        }
        info!(
            "Vulkan swapchain: {}x{}, {} images, {:?} {:?}",
            extent.width,
            extent.height,
            swapchain.images.len(),
            format.format,
            format.color_space
        );
        if is_hdr {
            swapchain.set_hdr_metadata();
        }
        Ok(swapchain)
    }

    fn create_pipelines(&mut self, pipeline: &Pipeline, format: vk::Format) -> Result<()> {
        let device = &self.gpu.device;
        let attachments = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
        let color = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
        let subpasses = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&color)];
        // The acquire semaphore is waited for in this stage
        let dependencies = [vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
        let info = vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpasses).dependencies(&dependencies);
        self.render_pass = unsafe { device.create_render_pass(&info, None) }?;

        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let rasterization = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
        let create = |entry_point: &CStr, blends: bool| {
            let stage = |stage, name| vk::PipelineShaderStageCreateInfo::default().stage(stage).module(pipeline.shader).name(name);
            let stages = [stage(vk::ShaderStageFlags::VERTEX, c"draw_quad"), stage(vk::ShaderStageFlags::FRAGMENT, entry_point)];
            let blend = [vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(blends)
                .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .src_alpha_blend_factor(vk::BlendFactor::ZERO)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE)
                .color_write_mask(vk::ColorComponentFlags::RGBA)];
            let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vertex_input)
                .input_assembly_state(&assembly)
                .viewport_state(&viewport)
                .rasterization_state(&rasterization)
                .multisample_state(&multisample)
                .color_blend_state(&blend)
                .dynamic_state(&dynamic)
                .layout(pipeline.layout)
                .render_pass(self.render_pass);
            unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }.map(|p| p[0]).map_err(|(_, e)| e)
        };
        self.video_pipeline = create(c"draw_video", false)?;
        self.overlay_pipeline = create(c"draw_overlay", true)?;
        Ok(())
    }

    fn set_hdr_metadata(&self) {
        let Some(functions) = &self.gpu.hdr_metadata_functions else { return };
        let Some(hdr) = get_hdr_metadata() else { return };
        let get_point = |x: u16, y: u16| vk::XYColorEXT { x: x as f32 / 50000.0, y: y as f32 / 50000.0 };
        let [red, green, blue] = hdr.display_primaries.map(|p| get_point(p.x, p.y));
        let metadata = vk::HdrMetadataEXT::default()
            .display_primary_red(red)
            .display_primary_green(green)
            .display_primary_blue(blue)
            .white_point(get_point(hdr.white_point.x, hdr.white_point.y))
            .max_luminance(hdr.max_display_luminance as f32)
            .min_luminance(hdr.min_display_luminance as f32 / 10000.0)
            .max_content_light_level(hdr.max_content_light_level as f32)
            .max_frame_average_light_level(hdr.max_frame_average_light_level as f32);
        unsafe { functions.set_hdr_metadata(&[self.swapchain], &[metadata]) };
    }
}

impl Drop for Swapchain {
    fn drop(&mut self) {
        let device = &self.gpu.device;
        unsafe {
            for image in &self.images {
                device.destroy_framebuffer(image.framebuffer, None);
                device.destroy_image_view(image.view, None);
                device.destroy_semaphore(image.rendered, None);
            }
            device.destroy_pipeline(self.video_pipeline, None);
            device.destroy_pipeline(self.overlay_pipeline, None);
            device.destroy_render_pass(self.render_pass, None);
            self.gpu.swapchain_functions.destroy_swapchain(self.swapchain, None);
            device.destroy_semaphore(self.acquired, None);
        }
    }
}

fn get_hdr_metadata() -> Option<SsHdrMetadata> {
    let mut hdr: SsHdrMetadata = unsafe { std::mem::zeroed() };
    unsafe { LiGetHdrMetadata(&mut hdr) }.then_some(hdr)
}

/// What software frames are copied to
struct Upload {
    format: AVPixelFormat,
    textures: Vec<Texture>,
    staging: StagingBuffer,
}

/// A frame whose images FFmpeg manages, with its lock held
struct LockedFrame<'a> {
    frames: *mut AVHWFramesContext,
    frame: &'a mut AVVkFrame,
}

impl<'a> LockedFrame<'a> {
    /// `frame` must be a Vulkan frame that outlives this
    unsafe fn new(frame: &AVFrame) -> LockedFrame<'a> {
        unsafe {
            let frames = (*frame.hw_frames_ctx).data.cast::<AVHWFramesContext>();
            let vk_frame = frame.data[0].cast::<AVVkFrame>();
            if let Some(lock) = (*(*frames).hwctx.cast::<AVVulkanFramesContext>()).lock_frame {
                lock(frames, vk_frame);
            }
            LockedFrame { frames, frame: &mut *vk_frame }
        }
    }

    fn get_context(&self) -> &AVVulkanFramesContext {
        unsafe { &*(*self.frames).hwctx.cast() }
    }

    fn get_image_count(&self) -> usize {
        self.frame.img.iter().take_while(|&&image| image as u64 != 0).count()
    }
}

impl Drop for LockedFrame<'_> {
    fn drop(&mut self) {
        if let Some(unlock) = self.get_context().unlock_frame {
            unsafe { unlock(self.frames, self.frame) };
        }
    }
}

struct RenderState {
    /// None in test decoders
    swapchain: Option<Swapchain>,
    /// The index of the swapchain image to render the next frame to
    image: Option<u32>,
    upload: Option<Upload>,
    /// Views of the last frame's images
    views: Vec<vk::ImageView>,
    /// Maps VA-API frames to Vulkan ones
    #[cfg(target_os = "linux")]
    mapped_frames: *mut AVBufferRef,
    /// The last frame, if it was mapped
    mapped_frame: Option<Frame>,
    /// The frames can't be mapped, so they go through the CPU
    #[cfg(target_os = "linux")]
    reads_back: bool,
    overlays: [Option<(Texture, StagingBuffer)>; 3],
}

#[derive(Default)]
struct PendingOverlay {
    surface: Option<Arc<overlay::Surface>>,
    is_changed: bool,
}

pub struct VulkanRenderer {
    source: FrameSource,
    window: *mut SDL_Window,
    state: Mutex<RenderState>,
    /// Indexed by `OverlayType`
    pending_overlays: Mutex<[PendingOverlay; 3]>,
    pipeline: Pipeline,
    surface: Option<Surface>,
    /// The VA-API device
    decode_device: *mut AVBufferRef,
    gpu: Arc<Gpu>,
    _library: VulkanLibrary,
}

// SAFETY: the Vulkan objects are only used under the state lock, and the queue under its own
unsafe impl Send for VulkanRenderer {}
unsafe impl Sync for VulkanRenderer {}

/// SDL counts how often the library was loaded. Test decoders may come without a window that did so.
struct VulkanLibrary;

impl VulkanLibrary {
    fn load() -> Option<VulkanLibrary> {
        if !unsafe { SDL_Vulkan_LoadLibrary(null::<c_char>()) } {
            warn!("SDL_Vulkan_LoadLibrary() failed: {}", get_sdl_error());
            return None;
        }
        Some(VulkanLibrary)
    }
}

impl Drop for VulkanLibrary {
    fn drop(&mut self) {
        unsafe { SDL_Vulkan_UnloadLibrary() };
    }
}

/// The VA-API device and the Vulkan device of the same GPU
#[cfg(target_os = "linux")]
fn open_vaapi(video_format: i32) -> std::result::Result<(*mut AVBufferRef, Gpu), InitFailure> {
    let mut decode_device = null_mut();
    let err = unsafe { av_hwdevice_ctx_create(&mut decode_device, AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, null(), null_mut(), 0) };
    if err < 0 {
        error!("Failed to initialize VAAPI: {err}");
        return Err(InitFailure::NoSoftwareSupport);
    }
    let gpu = open_hw_device(None, decode_device)
        .and_then(Gpu::new)
        // Frames are read back then
        .or_else(|| Gpu::open(FrameSource::Software, video_format));
    let Some(gpu) = gpu else {
        unsafe { av_buffer_unref(&mut decode_device) };
        return Err(InitFailure::NoSoftwareSupport);
    };
    // We avoid the Nvidia VAAPI driver because:
    // - It can hang in vaSyncSurface() during buffer import (older versions in particular)
    // - The 16-bpc planar types cannot be imported into Vulkan due to incompatible DRM modifiers
    let vendor = unsafe { gpu.instance.get_physical_device_properties(gpu.physical_device) }.vendor_id;
    if vendor == 0x10DE && get_env_override("FORCE_VAAPI").unwrap_or(0) == 0 {
        warn!("Deprioritizing VAAPI for NVIDIA driver. Set FORCE_VAAPI=1 to override.");
        unsafe { av_buffer_unref(&mut decode_device) };
        return Err(InitFailure::NoSoftwareSupport);
    }
    Ok((decode_device, gpu))
}

impl VulkanRenderer {
    pub fn new(source: FrameSource, params: &DecoderParams) -> std::result::Result<Arc<VulkanRenderer>, InitFailure> {
        let library = VulkanLibrary::load().ok_or(InitFailure::NoSoftwareSupport)?;
        let (decode_device, gpu) = match source {
            #[cfg(target_os = "linux")]
            FrameSource::Vaapi => open_vaapi(params.video_format)?,
            _ => (null_mut(), Gpu::open(source, params.video_format).ok_or(InitFailure::Unknown)?),
        };
        info!("Vulkan rendering device chosen: {}", gpu.name);
        let gpu = Arc::new(gpu);
        let log_error = |e: vk::Result| {
            error!("Vulkan renderer setup failed: {e}");
            InitFailure::Unknown
        };
        let pipeline = Pipeline::new(&gpu).map_err(log_error)?;
        let surface = if params.test_only { None } else { Some(Surface::new(&gpu, params).map_err(log_error)?) };
        let renderer = VulkanRenderer {
            source,
            window: params.window,
            state: Mutex::new(RenderState {
                swapchain: None,
                image: None,
                upload: None,
                views: Vec::new(),
                #[cfg(target_os = "linux")]
                mapped_frames: null_mut(),
                mapped_frame: None,
                #[cfg(target_os = "linux")]
                reads_back: false,
                overlays: Default::default(),
            }),
            pending_overlays: Default::default(),
            pipeline,
            surface,
            decode_device,
            gpu,
            _library: library,
        };
        renderer.update_swapchain(&mut renderer.state.lock().unwrap(), false).map_err(log_error)?;
        Ok(Arc::new(renderer))
    }

    /// Recreates the swapchain
    fn update_swapchain(&self, st: &mut RenderState, is_hdr: bool) -> Result<()> {
        let Some(surface) = &self.surface else { return Ok(()) };
        self.gpu.wait_idle();
        st.image = None;
        let Some(size) = self.get_window_size() else { return Ok(()) };
        st.swapchain = Some(Swapchain::new(surface, &self.pipeline, size, is_hdr, st.swapchain.as_ref())?);
        Ok(())
    }

    /// None while the window is minimized
    fn get_window_size(&self) -> Option<(u32, u32)> {
        let (mut width, mut height) = (0, 0);
        unsafe { SDL_GetWindowSizeInPixels(self.window, &mut width, &mut height) };
        (width > 0 && height > 0).then_some((width as u32, height as u32))
    }

    /// Waits for the last frame and frees what it used
    fn finish_last_frame(&self, st: &mut RenderState) -> Result<()> {
        unsafe { self.gpu.device.wait_for_fences(&[self.pipeline.fence], true, u64::MAX) }?;
        for view in st.views.drain(..) {
            unsafe { self.gpu.device.destroy_image_view(view, None) };
        }
        st.mapped_frame = None;
        Ok(())
    }

    fn acquire_image(&self, st: &mut RenderState) -> Result<()> {
        // Hidden windows may never get an image
        const TIMEOUT_NS: u64 = 250_000_000;
        for _ in 0..2 {
            let Some(swapchain) = &st.swapchain else { return Ok(()) };
            let acquire = unsafe {
                self.gpu.swapchain_functions.acquire_next_image(swapchain.swapchain, TIMEOUT_NS, swapchain.acquired, vk::Fence::null())
            };
            match acquire {
                Ok((image, _)) => {
                    st.image = Some(image);
                    return Ok(());
                }
                Err(vk::Result::TIMEOUT | vk::Result::NOT_READY) => return Ok(()),
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    let is_hdr = swapchain.is_hdr;
                    self.update_swapchain(st, is_hdr)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn prepare_image(&self, st: &mut RenderState) -> Result<()> {
        self.finish_last_frame(st)?;
        let size = self.get_window_size();
        if size.is_some() && st.swapchain.as_ref().is_none_or(|s| Some((s.width, s.height)) != size) {
            let is_hdr = st.swapchain.as_ref().is_some_and(|s| s.is_hdr);
            self.update_swapchain(st, is_hdr)?;
        }
        if st.image.is_none() {
            self.acquire_image(st)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn map_frame(&self, st: &mut RenderState, frame: &AVFrame) -> Option<Frame> {
        unsafe {
            let is_current = st.mapped_frames.as_ref().is_some_and(|mapped| {
                let source = (*mapped.data.cast::<AVHWFramesContext>()).user_opaque;
                source == (*frame.hw_frames_ctx).data.cast()
            });
            if !is_current {
                av_buffer_unref(&mut st.mapped_frames);
                let err = av_hwframe_ctx_create_derived(
                    &mut st.mapped_frames,
                    AVPixelFormat::AV_PIX_FMT_VULKAN,
                    self.gpu.hw_device,
                    frame.hw_frames_ctx,
                    AV_HWFRAME_MAP_READ as c_int,
                );
                if err < 0 {
                    warn!("Deriving Vulkan frames from VAAPI failed: {err}");
                    return None;
                }
                // The derived context references the source, so that its address stays unique
                (*(*st.mapped_frames).data.cast::<AVHWFramesContext>()).user_opaque = (*frame.hw_frames_ctx).data.cast();
            }
            let mut mapped = Frame::alloc()?;
            mapped.format = AVPixelFormat::AV_PIX_FMT_VULKAN as c_int;
            mapped.hw_frames_ctx = av_buffer_ref(st.mapped_frames);
            let err = av_hwframe_map(mapped.as_ptr(), frame, AV_HWFRAME_MAP_READ as c_int);
            if err < 0 {
                warn!("Mapping a VAAPI frame to Vulkan failed: {err}");
                return None;
            }
            av_frame_copy_props(mapped.as_ptr(), frame);
            Some(mapped)
        }
    }

    /// The frame to use in place of a VA-API one, which is mapped or read back
    #[cfg(target_os = "linux")]
    fn import_frame(&self, st: &mut RenderState, frame: &AVFrame) -> Option<Frame> {
        if !st.reads_back {
            if let Some(mapped) = self.map_frame(st, frame) {
                return Some(mapped);
            }
            warn!("VAAPI frames will be copied through the CPU");
            st.reads_back = true;
        }
        read_back_frame(frame)
    }

    /// Records the copy of a software frame to our textures
    fn record_frame_upload(&self, st: &mut RenderState, frame: &AVFrame, layout: &PlaneLayout) -> Result<()> {
        let format = get_frame_sw_pixel_format(frame);
        let get_size = |plane: &Plane| {
            (-(-frame.width >> plane.shift_w) as u32, -(-frame.height >> plane.shift_h) as u32)
        };
        let sizes: Vec<_> = layout.planes.iter().enumerate().map(|(i, p)| frame.linesize[i] as usize * get_size(p).1 as usize).collect();
        let total = sizes.iter().map(|size| size.next_multiple_of(16)).sum();
        let is_current = st.upload.as_ref().is_some_and(|upload| {
            upload.format == format && upload.staging.size >= total && (upload.textures[0].width, upload.textures[0].height) == get_size(&layout.planes[0])
        });
        if !is_current {
            st.upload = None;
            let textures = layout.planes.iter().map(|plane| {
                let (width, height) = get_size(plane);
                Texture::new(&self.gpu, plane.format, width, height)
            });
            st.upload = Some(Upload { format, textures: textures.collect::<Result<_>>()?, staging: StagingBuffer::new(&self.gpu, total)? });
        }
        let upload = st.upload.as_ref().unwrap();
        let mut offset = 0;
        for (i, (plane, size)) in layout.planes.iter().zip(sizes).enumerate() {
            unsafe { std::ptr::copy_nonoverlapping(frame.data[i], upload.staging.data.add(offset), size) };
            let row_length = (frame.linesize[i] / plane.bytes_per_pixel) as u32;
            upload.textures[i].record_upload(self.pipeline.commands, upload.staging.buffer, offset, row_length);
            offset += size.next_multiple_of(16);
        }
        Ok(())
    }

    /// Records the transition of a Vulkan frame's images to what the shader samples, and returns their size
    fn record_frame_import(&self, st: &mut RenderState, frame: &LockedFrame, layout: &PlaneLayout) -> Result<(i32, i32)> {
        let images = frame.get_image_count();
        let formats = frame.get_context().format;
        for (i, plane) in layout.planes.iter().enumerate() {
            let view = if images == 1 && layout.planes.len() > 1 {
                let aspect = [vk::ImageAspectFlags::PLANE_0, vk::ImageAspectFlags::PLANE_1, vk::ImageAspectFlags::PLANE_2][i];
                self.gpu.create_view(vk::Image::from_raw(frame.frame.img[0] as u64), plane.format, aspect)
            } else {
                let format = vk::Format::from_raw(formats[i] as i32);
                self.gpu.create_view(vk::Image::from_raw(frame.frame.img[i] as u64), format, vk::ImageAspectFlags::COLOR)
            };
            st.views.push(view?);
        }
        let barriers: Vec<_> = (0..images)
            .map(|i| {
                let family = frame.frame.queue_family[i];
                let (src_family, dst_family) = if family == vk::QUEUE_FAMILY_IGNORED || family == self.gpu.queue_family {
                    (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
                } else {
                    (family, self.gpu.queue_family)
                };
                vk::ImageMemoryBarrier::default()
                    .image(vk::Image::from_raw(frame.frame.img[i] as u64))
                    .old_layout(vk::ImageLayout::from_raw(frame.frame.layout[i] as i32))
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .src_queue_family_index(src_family)
                    .dst_queue_family_index(dst_family)
                    .subresource_range(get_subresource_range(vk::ImageAspectFlags::COLOR))
            })
            .collect();
        // The frame's semaphores are waited for in this stage
        let stage = vk::PipelineStageFlags::FRAGMENT_SHADER;
        unsafe { self.gpu.device.cmd_pipeline_barrier(self.pipeline.commands, stage, stage, Default::default(), &[], &[], &barriers) };
        let frames = unsafe { &*frame.frames };
        Ok((frames.width, frames.height))
    }

    /// Records the copies of overlays that changed
    fn record_overlay_uploads(&self, st: &mut RenderState) -> Result<()> {
        // If an overlay is being updated, just draw the old one this frame
        let Ok(mut pending) = self.pending_overlays.try_lock() else { return Ok(()) };
        for (i, (pending, texture)) in pending.iter_mut().zip(&mut st.overlays).enumerate() {
            if !std::mem::take(&mut pending.is_changed) {
                continue;
            }
            *texture = None;
            let Some(surface) = pending.surface.take() else { continue };
            let staging = StagingBuffer::new(&self.gpu, surface.pixels.len())?;
            unsafe { std::ptr::copy_nonoverlapping(surface.pixels.as_ptr(), staging.data, surface.pixels.len()) };
            let new = Texture::new(&self.gpu, vk::Format::B8G8R8A8_UNORM, surface.width as u32, surface.height as u32)?;
            new.record_upload(self.pipeline.commands, staging.buffer, 0, (surface.pitch / 4) as u32);
            self.pipeline.bind_planes(i + 1, &[new.view]);
            *texture = Some((new, staging));
        }
        Ok(())
    }

    fn get_video_constants(&self, frame: &AVFrame, layout: &PlaneLayout, swapchain: &Swapchain, (width, height): (i32, i32)) -> Constants {
        let (matrix, offsets) = get_frame_premultiplied_csc_constants(frame);
        let [chroma_x, chroma_y] = get_frame_chroma_cositing_offsets(frame);
        // Limit chroma texcoords to avoid sampling from alignment texels
        let get_uv_max = |size: c_int, texture_size: c_int| if size != texture_size { (size - 1) as f32 / texture_size as f32 } else { 1.0 };
        let is_pq = frame.color_trc == AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
        let peak = get_hdr_metadata().map_or(0, |hdr| hdr.max_display_luminance);
        // Scale video to the window size while preserving aspect ratio
        let rect = scale_to_window(frame.width, frame.height, swapchain.width as i32, swapchain.height as i32);
        Constants {
            rect: get_normalized_rect(rect, swapchain),
            // Don't sample from the alignment padding area
            uv_scale: [frame.width as f32 / width as f32, frame.height as f32 / height as f32],
            chroma_offset: [chroma_x / width as f32, chroma_y / height as f32],
            chroma_uv_max: [get_uv_max(frame.width, width), get_uv_max(frame.height, height)],
            sample_scale: layout.sample_scale,
            channels: layout.channels,
            csc: std::array::from_fn(|i| [matrix[i * 3], matrix[i * 3 + 1], matrix[i * 3 + 2], offsets[i]]),
            flags: if is_pq && !swapchain.is_hdr { FLAG_TONE_MAP } else { 0 },
            source_peak: if peak == 0 { 1000.0 } else { peak as f32 },
            padding: [0; 2],
        }
    }

    fn record_draws(&self, st: &RenderState, image: u32, video: &Constants) {
        let device = &self.gpu.device;
        let commands = self.pipeline.commands;
        let swapchain = st.swapchain.as_ref().unwrap();
        let area = vk::Rect2D { extent: vk::Extent2D { width: swapchain.width, height: swapchain.height }, ..Default::default() };
        let clear = [vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } }];
        let info = vk::RenderPassBeginInfo::default()
            .render_pass(swapchain.render_pass)
            .framebuffer(swapchain.images[image as usize].framebuffer)
            .render_area(area)
            .clear_values(&clear);
        unsafe {
            device.cmd_begin_render_pass(commands, &info, vk::SubpassContents::INLINE);
            let viewport = vk::Viewport {
                width: swapchain.width as f32,
                height: swapchain.height as f32,
                max_depth: 1.0,
                ..Default::default()
            };
            device.cmd_set_viewport(commands, 0, &[viewport]);
            device.cmd_set_scissor(commands, 0, &[area]);
        }
        self.pipeline.record_quad(swapchain.video_pipeline, 0, video);
        for (kind, overlay) in OverlayType::ALL.into_iter().zip(&st.overlays) {
            let Some((texture, _)) = overlay else { continue };
            let (width, height) = (texture.width as i32, texture.height as i32);
            let (window_width, window_height) = (swapchain.width as i32, swapchain.height as i32);
            let (x, y) = match kind {
                OverlayType::StatusUpdate => (0, (window_height - height).max(0)),
                OverlayType::Debug => (0, 0),
                OverlayType::QuickMenu => (((window_width - width) / 2).max(0), ((window_height - height) / 2).max(0)),
            };
            let constants = Constants {
                rect: get_normalized_rect(SDL_Rect { x, y, w: width, h: height }, swapchain),
                flags: if swapchain.is_hdr { FLAG_PQ_OUTPUT } else { 0 },
                ..Default::default()
            };
            self.pipeline.record_quad(swapchain.overlay_pipeline, kind as usize + 1, &constants);
        }
        unsafe { device.cmd_end_render_pass(commands) };
    }

    fn submit(&self, swapchain: &Swapchain, image: u32, frame: Option<&mut LockedFrame>) -> Result<()> {
        let rendered = swapchain.images[image as usize].rendered;
        let mut waits = vec![swapchain.acquired];
        let mut wait_stages = vec![vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let mut signals = vec![rendered];
        // Binary semaphores ignore their value
        let (mut wait_values, mut signal_values) = (vec![0], vec![0]);
        if let Some(frame) = &frame {
            for i in 0..frame.get_image_count() {
                let semaphore = vk::Semaphore::from_raw(frame.frame.sem[i] as u64);
                waits.push(semaphore);
                wait_stages.push(vk::PipelineStageFlags::FRAGMENT_SHADER);
                wait_values.push(frame.frame.sem_value[i]);
                signals.push(semaphore);
                signal_values.push(frame.frame.sem_value[i] + 1);
            }
        }
        let mut timeline =
            vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&wait_values).signal_semaphore_values(&signal_values);
        let commands = [self.pipeline.commands];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&waits)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&commands)
            .signal_semaphores(&signals)
            .push_next(&mut timeline);
        let _lock = self.gpu.lock_queue();
        unsafe {
            self.gpu.device.reset_fences(&[self.pipeline.fence])?;
            self.gpu.device.queue_submit(self.gpu.queue, &[submit], self.pipeline.fence)?;
        }
        if let Some(frame) = frame {
            for i in 0..frame.get_image_count() {
                frame.frame.sem_value[i] += 1;
                frame.frame.layout[i] = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL.as_raw() as _;
                if frame.frame.queue_family[i] != vk::QUEUE_FAMILY_IGNORED {
                    frame.frame.queue_family[i] = self.gpu.queue_family;
                }
            }
        }
        let (swapchains, images, waits) = ([swapchain.swapchain], [image], [rendered]);
        let present = vk::PresentInfoKHR::default().wait_semaphores(&waits).swapchains(&swapchains).image_indices(&images);
        match unsafe { self.gpu.swapchain_functions.queue_present(self.gpu.queue, &present) } {
            // The swapchain is recreated when the next image is acquired
            Ok(_) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn render(&self, st: &mut RenderState, frame: &AVFrame) -> Result<()> {
        self.finish_last_frame(st)?;
        let is_pq = frame.color_trc == AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
        let is_hdr = is_pq && self.surface.as_ref().is_some_and(|s| s.hdr_format.is_some());
        if st.swapchain.as_ref().is_some_and(|s| s.is_hdr != is_hdr) {
            self.update_swapchain(st, is_hdr)?;
            self.acquire_image(st)?;
        }
        // If wait_to_render() failed to get an image, the window is probably hidden
        let Some(image) = st.image else { return Ok(()) };

        let imported;
        #[cfg(target_os = "linux")]
        let frame = if self.source == FrameSource::Vaapi {
            let Some(new) = self.import_frame(st, frame) else { return Ok(()) };
            imported = Some(new);
            &**imported.as_ref().unwrap()
        } else {
            imported = None;
            frame
        };
        #[cfg(not(target_os = "linux"))]
        {
            imported = None;
        }
        let Some(layout) = get_plane_layout(get_frame_sw_pixel_format(frame)) else {
            error!("Unsupported pixel format: {:?}", get_frame_sw_pixel_format(frame));
            return Ok(());
        };

        let device = &self.gpu.device;
        let commands = self.pipeline.commands;
        let info = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        unsafe { device.begin_command_buffer(commands, &info) }?;
        // SAFETY: pacer and `imported` keep the frame alive
        let mut locked = (frame.format == AVPixelFormat::AV_PIX_FMT_VULKAN as c_int).then(|| unsafe { LockedFrame::new(frame) });
        let size = if let Some(locked) = &locked {
            let size = self.record_frame_import(st, locked, &layout)?;
            self.pipeline.bind_planes(0, &st.views);
            size
        } else {
            self.record_frame_upload(st, frame, &layout)?;
            let views: Vec<_> = st.upload.as_ref().unwrap().textures.iter().map(|t| t.view).collect();
            self.pipeline.bind_planes(0, &views);
            (frame.width, frame.height)
        };
        self.record_overlay_uploads(st)?;
        let swapchain = st.swapchain.as_ref().unwrap();
        self.record_draws(st, image, &self.get_video_constants(frame, &layout, swapchain, size));
        unsafe { device.end_command_buffer(commands) }?;
        st.image = None;
        let result = self.submit(st.swapchain.as_ref().unwrap(), image, locked.as_mut());
        drop(locked);
        st.mapped_frame = imported;
        result
    }

    fn lock_state(&self) -> MutexGuard<'_, RenderState> {
        self.state.lock().unwrap()
    }
}

fn get_normalized_rect(rect: SDL_Rect, swapchain: &Swapchain) -> [f32; 4] {
    let (x_scale, y_scale) = (2.0 / swapchain.width as f32, 2.0 / swapchain.height as f32);
    [
        rect.x as f32 * x_scale - 1.0,
        rect.y as f32 * y_scale - 1.0,
        (rect.x + rect.w) as f32 * x_scale - 1.0,
        (rect.y + rect.h) as f32 * y_scale - 1.0,
    ]
}

impl Renderer for VulkanRenderer {
    fn get_type(&self) -> RendererType {
        self.source.get_renderer_type()
    }

    fn prepare_decoder_context(&self, ctx: &mut AVCodecContext) -> bool {
        if !self.source.is_software() {
            let device = if self.decode_device.is_null() { self.gpu.hw_device } else { self.decode_device };
            ctx.hw_device_ctx = unsafe { av_buffer_ref(device) };
        }
        info!("Using Vulkan renderer with {} decoding", self.get_type().get_name());
        true
    }

    fn wait_to_render(&self) {
        if let Err(e) = self.prepare_image(&mut self.lock_state()) {
            error!("Preparing the next frame failed: {e}");
            push_render_device_reset();
        }
    }

    fn render_frame(&self, frame: &mut Frame) {
        if let Err(e) = self.render(&mut self.lock_state(), frame) {
            error!("Rendering failed: {e}");
            push_render_device_reset();
        }
    }

    fn test_render_frame(&self, frame: &AVFrame) -> bool {
        #[cfg(target_os = "linux")]
        if self.source == FrameSource::Vaapi {
            let Some(frame) = self.import_frame(&mut self.lock_state(), frame) else { return false };
            return get_plane_layout(get_frame_sw_pixel_format(&frame)).is_some();
        }
        get_plane_layout(get_frame_sw_pixel_format(frame)).is_some()
    }

    fn get_decoder_capabilities(&self) -> c_int {
        CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1
    }

    fn get_decoder_colorspace(&self) -> c_int {
        COLORSPACE_REC_709
    }

    fn is_pixel_format_supported(&self, video_format: i32, format: AVPixelFormat) -> bool {
        self.source.is_software() && super::is_software_format_supported(video_format, format)
    }

    fn set_hdr_mode(&self, enabled: bool) {
        if enabled && let Some(swapchain) = self.lock_state().swapchain.as_ref().filter(|s| s.is_hdr) {
            swapchain.set_hdr_metadata();
        }
    }

    fn notify_window_changed(&self, _: Option<(i32, i32)>, _: Option<SDL_DisplayID>) -> bool {
        // wait_to_render() follows the window's size
        true
    }

    fn notify_overlay_updated(&self, kind: OverlayType) {
        let surface = overlay::get_surface(kind);
        self.pending_overlays.lock().unwrap()[kind as usize] = PendingOverlay { surface, is_changed: true };
    }
}

impl Drop for VulkanRenderer {
    fn drop(&mut self) {
        self.gpu.wait_idle();
        let st = self.state.get_mut().unwrap();
        for view in st.views.drain(..) {
            unsafe { self.gpu.device.destroy_image_view(view, None) };
        }
        st.mapped_frame = None;
        #[cfg(target_os = "linux")]
        unsafe {
            av_buffer_unref(&mut st.mapped_frames)
        };
        st.upload = None;
        st.overlays = Default::default();
        st.swapchain = None;
        unsafe { av_buffer_unref(&mut self.decode_device) };
    }
}
