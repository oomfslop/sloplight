//! Input of FFmpeg's Vulkan Video encoders

use std::ffi::{CStr, CString, c_int};
use std::sync::Arc;
use std::{ptr, slice};

use ash::vk;
use log::{error, info};

use super::snapshot::SnapshotDevice;
use super::vulkan::{self, BGRA, Gpu, Identity, Pipeline, Texture};
use super::{Content, ConverterParams, LinuxImage, prepare_frame};
use crate::linux_capture::Cursor;
use crate::settings;
use crate::video::backend::{AvcodecConverter, Converted, Converter, Image};
use crate::video::ffmpeg::linux::{AVVkFrame, AVVulkanDeviceContext, AVVulkanFramesContext};
use crate::video::ffmpeg::{self, sys};

/// Finds the index of the device with that DRM node, as FFmpeg counts them, and its UUID
fn find_device(node: &str) -> Option<(usize, [u8; vk::UUID_SIZE])> {
    let number = vulkan::get_node_number(node)?;
    let entry = vulkan::get_entry()?;
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
    let info = vk::InstanceCreateInfo::default().application_info(&app);
    unsafe {
        let instance = entry.create_instance(&info, None).ok()?;
        let found = (instance.enumerate_physical_devices().unwrap_or_default())
            .into_iter()
            .map(|device| Identity::read(&instance, device))
            .enumerate()
            .find(|(_, identity)| identity.has_node(number))
            .map(|(index, identity)| (index, identity.uuid));
        instance.destroy_instance(None);
        found
    }
}

/// `device` is a DRM node, or a part of a name or an index. `is_exact` refuses any other device.
fn create_device_context(device: &str, is_exact: bool) -> Option<ffmpeg::Buffer> {
    let create = |device: Option<&str>| {
        let device = device.and_then(|device| CString::new(device).ok());
        let device = device.as_deref().map_or(ptr::null(), CStr::as_ptr);
        let mut buffer = ptr::null_mut();
        let result = unsafe {
            sys::av_hwdevice_ctx_create(
                &mut buffer,
                sys::AV_HWDEVICE_TYPE_VULKAN,
                device,
                ptr::null_mut(),
                0,
            )
        };
        if result < 0 {
            error!(
                "Couldn't create a Vulkan device: {}",
                ffmpeg::describe_error(result)
            );
            return None;
        }
        unsafe { ffmpeg::Buffer::from_raw(buffer) }
    };
    let found = if !device.starts_with('/') {
        Some(device)
            .filter(|device| !device.is_empty())
            .and_then(|device| create(Some(device)))
    } else if let Some((index, uuid)) = find_device(device) {
        create(Some(&index.to_string())).filter(|buffer| {
            let is_same = unsafe { get_identity(buffer) }.uuid == uuid;
            if !is_same {
                error!("FFmpeg selected a Vulkan device that isn't {device}");
            }
            is_same
        })
    } else {
        if is_exact {
            error!("Couldn't find a Vulkan device for {device}");
        }
        None
    };
    if found.is_some() || is_exact {
        return found;
    }
    create(None)
}

/// The Vulkan part of an initialized device context
fn get_context(buffer: &ffmpeg::Buffer) -> *mut AVVulkanDeviceContext {
    unsafe {
        let context = (*buffer.as_ptr()).data.cast::<sys::AVHWDeviceContext>();
        (*context).hwctx.cast()
    }
}

unsafe fn load_instance(context: &AVVulkanDeviceContext) -> ash::Instance {
    let functions = ash::StaticFn {
        get_instance_proc_addr: context.get_proc_addr,
    };
    unsafe { ash::Instance::load(&functions, context.inst) }
}

unsafe fn get_identity(buffer: &ffmpeg::Buffer) -> Identity {
    unsafe {
        let context = &*get_context(buffer);
        Identity::read(&load_instance(context), context.phys_dev)
    }
}

#[repr(C)]
struct PushConstants {
    matrix: [[f32; 4]; 3],
    /// Scale and offset of the results
    luma_range: [f32; 2],
    chroma_range: [f32; 2],
    source_offset: [i32; 2],
    source_size: [i32; 2],
    size: [i32; 2],
    cursor_position: [i32; 2],
    /// The width is 0 for none
    cursor_size: [i32; 2],
    is_y_inverted: i32,
}

/// What a submission uses until the GPU is done
struct Slot {
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    is_pending: bool,
    source: Option<Texture>,
    snapshots: SnapshotDevice,
}

struct Graphics {
    slots: Vec<Slot>,
    next_slot: usize,
    pool: vk::CommandPool,
    /// Of the frame
    planes: [vk::ImageView; 2],
    /// And the serial of its pixels
    cursor: Option<(Texture, u64)>,
    pipeline: Pipeline,
    queue: vk::Queue,
    gpu: Arc<Gpu>,
}

impl Graphics {
    unsafe fn new(context: &AVVulkanDeviceContext) -> Result<Self, String> {
        const SLOTS: u32 = 3;

        let families = &context.qf[..context.nb_qf as usize];
        let family = (families.iter())
            .find(|family| family.num > 0 && family.flags.contains(vk::QueueFlags::COMPUTE))
            .ok_or("no compute queue family in the Vulkan device")?
            .idx as u32;
        let extensions = match context.nb_enabled_dev_extensions {
            0 => &[],
            count => unsafe {
                slice::from_raw_parts(context.enabled_dev_extensions, count as usize)
            },
        };
        let extensions: Vec<_> = (extensions.iter())
            .map(|name| unsafe { CStr::from_ptr(*name) })
            .collect();
        unsafe {
            let instance = load_instance(context);
            let device = ash::Device::load(instance.fp_v1_0(), context.act_dev);
            let gpu = Arc::new(Gpu::new(
                instance,
                context.phys_dev,
                device,
                family,
                &extensions,
                false,
            ));
            info!("Vulkan encode using GPU: {}", gpu.identity.name);
            let pipeline = Pipeline::new(
                &gpu,
                include_bytes!(concat!(env!("OUT_DIR"), "/rgb2yuv.spv")),
                &[
                    vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                    vk::DescriptorType::STORAGE_IMAGE,
                    vk::DescriptorType::STORAGE_IMAGE,
                    vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                ],
                size_of::<PushConstants>() as u32,
                SLOTS,
            )?;
            let mut graphics = Self {
                slots: Vec::new(),
                next_slot: 0,
                pool: vk::CommandPool::null(),
                planes: [vk::ImageView::null(); 2],
                cursor: None,
                pipeline,
                queue: gpu.device.get_device_queue(family, 0),
                gpu,
            };
            let device = &graphics.gpu.device;
            let describe = |e| format!("creating Vulkan command buffers failed: {e}");
            let info = vk::CommandPoolCreateInfo::default()
                .queue_family_index(family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            graphics.pool = device.create_command_pool(&info, None).map_err(describe)?;
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(graphics.pool)
                .command_buffer_count(SLOTS);
            for commands in device.allocate_command_buffers(&info).map_err(describe)? {
                graphics.slots.push(Slot {
                    commands,
                    fence: device
                        .create_fence(&vk::FenceCreateInfo::default(), None)
                        .map_err(describe)?,
                    is_pending: false,
                    source: None,
                    snapshots: SnapshotDevice::default(),
                });
            }
            Ok(graphics)
        }
    }

    fn wait(gpu: &Gpu, slot: &mut Slot) -> Result<(), String> {
        if slot.is_pending {
            unsafe { gpu.device.wait_for_fences(&[slot.fence], true, u64::MAX) }
                .map_err(|e| format!("waiting for a Vulkan submission failed: {e}"))?;
            slot.is_pending = false;
        }
        Ok(())
    }

    fn load_cursor(&mut self, cursor: Option<&Cursor>) -> Result<(), String> {
        let serial = cursor.map_or(0, |cursor| cursor.serial);
        // The shader needs a texture also without a cursor
        if (self.cursor.as_ref()).is_some_and(|loaded| cursor.is_none() || loaded.1 == serial) {
            return Ok(());
        }
        for slot in &mut self.slots {
            Self::wait(&self.gpu, slot)?;
        }
        self.cursor = Some((Texture::upload_cursor(&self.gpu, cursor)?, serial));
        Ok(())
    }

    /// Waits for a slot and gives it the picture
    fn load(&mut self, params: &ConverterParams, image: &LinuxImage) -> Result<usize, String> {
        let id = self.next_slot;
        self.next_slot = (id + 1) % self.slots.len();
        let slot = &mut self.slots[id];
        Self::wait(&self.gpu, slot)?;
        slot.source = None;

        let mut cursor = None;
        let source = match &image.content {
            Content::Empty => Texture::upload(&self.gpu, &[0, 0, 0, 255], (1, 1), 4, BGRA),
            Content::Memory { data, row_pitch } => {
                let size = (params.size.0 as u32, params.size.1 as u32);
                Texture::upload(&self.gpu, data, size, *row_pitch, BGRA)
            }
            Content::Surface(content) => {
                cursor = content.cursor.as_ref();
                let node = self.gpu.identity.get_render_node();
                Texture::load(
                    &self.gpu,
                    &content.surface,
                    &mut slot.snapshots,
                    node.as_deref(),
                    true,
                )
            }
            Content::Cuda(_) => Err("Vulkan can't read CUDA textures".into()),
        };
        slot.source = Some(source?);
        self.load_cursor(cursor)?;
        Ok(id)
    }

    /// Sets the planes of the frame up, once
    unsafe fn load_target(&mut self, frame: &AVVkFrame, is_ten_bit: bool) -> Result<(), String> {
        if self.planes[1] != vk::ImageView::null() {
            return Ok(());
        }
        let formats = if is_ten_bit {
            [vk::Format::R16_UNORM, vk::Format::R16G16_UNORM]
        } else {
            [vk::Format::R8_UNORM, vk::Format::R8G8_UNORM]
        };
        let sources = match count_images(frame)? {
            1 => [
                (frame.img[0], vk::ImageAspectFlags::PLANE_0),
                (frame.img[0], vk::ImageAspectFlags::PLANE_1),
            ],
            _ => [
                (frame.img[0], vk::ImageAspectFlags::COLOR),
                (frame.img[1], vk::ImageAspectFlags::COLOR),
            ],
        };
        for ((view, format), (image, aspect)) in self.planes.iter_mut().zip(formats).zip(sources) {
            let info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(
                    vk::ImageSubresourceRange::default()
                        .aspect_mask(aspect)
                        .level_count(1)
                        .layer_count(1),
                );
            *view = unsafe { self.gpu.device.create_image_view(&info, None) }
                .map_err(|e| format!("creating a view of the encoder's frame failed: {e}"))?;
        }
        Ok(())
    }

    unsafe fn record(
        &self,
        id: usize,
        frame: &AVVkFrame,
        constants: &PushConstants,
    ) -> Result<(), String> {
        let describe = |e| format!("recording Vulkan commands failed: {e}");
        let Slot {
            commands, source, ..
        } = &self.slots[id];
        let commands = *commands;
        let source = source.as_ref().ok_or("no picture")?;
        let (cursor, _) = self.cursor.as_ref().ok_or("no cursor")?;
        let device = &self.gpu.device;
        let pipeline = &self.pipeline;
        let images = count_images(frame)?;
        unsafe {
            pipeline.bind_texture(id, 0, source);
            pipeline.bind_storage(id, 1, self.planes[0]);
            pipeline.bind_storage(id, 2, self.planes[1]);
            pipeline.bind_texture(id, 3, cursor);

            let info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            device
                .begin_command_buffer(commands, &info)
                .map_err(describe)?;
            source.record_acquire(commands);
            cursor.record_acquire(commands);
            let barriers: Vec<_> = (0..images)
                .map(|id| {
                    let owner = frame.queue_family[id];
                    let access = frame.access[id];
                    vk::ImageMemoryBarrier2::default()
                        .src_stage_mask(if access.is_empty() {
                            vk::PipelineStageFlags2::NONE
                        } else {
                            vk::PipelineStageFlags2::ALL_COMMANDS
                        })
                        .src_access_mask(vk::AccessFlags2::from_raw(access.as_raw().into()))
                        .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                        .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                        .old_layout(frame.layout[id])
                        .new_layout(vk::ImageLayout::GENERAL)
                        .image(frame.img[id])
                        .subresource_range(
                            vk::ImageSubresourceRange::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .level_count(1)
                                .layer_count(1),
                        )
                        .src_queue_family_index(owner)
                        .dst_queue_family_index(if owner == vk::QUEUE_FAMILY_IGNORED {
                            owner
                        } else {
                            self.gpu.family
                        })
                })
                .collect();
            let info = vk::DependencyInfo::default().image_memory_barriers(&barriers);
            device.cmd_pipeline_barrier2(commands, &info);
            device.cmd_push_constants(
                commands,
                pipeline.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                slice::from_raw_parts(ptr::from_ref(constants).cast(), size_of::<PushConstants>()),
            );
            let size = (constants.size[0] as u32, constants.size[1] as u32);
            pipeline.record(commands, id, size);
            source.record_release(commands);
            device.end_command_buffer(commands).map_err(describe)
        }
    }

    /// Submits the slot, after what uses the frame, and tells FFmpeg what the frame is in then
    unsafe fn submit(
        &mut self,
        id: usize,
        frame: &mut AVVkFrame,
        context: *mut sys::AVHWDeviceContext,
    ) -> Result<(), String> {
        let images = count_images(frame)?;
        let semaphores = &frame.sem[..images];
        if semaphores.contains(&vk::Semaphore::null()) {
            return Err("FFmpeg's Vulkan frame has no timeline semaphores".into());
        }
        let vulkan = unsafe { &*(*context).hwctx.cast::<AVVulkanDeviceContext>() };
        let (Some(lock), Some(unlock)) = (vulkan.lock_queue, vulkan.unlock_queue) else {
            return Err("FFmpeg can't synchronize its Vulkan queue".into());
        };
        let slot = &mut self.slots[id];
        let device = &self.gpu.device;
        let waited = &frame.sem_value[..images];
        let signaled: Vec<u64> = waited.iter().map(|value| value + 1).collect();
        let stages = vec![vk::PipelineStageFlags::COMPUTE_SHADER; images];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(waited)
            .signal_semaphore_values(&signaled);
        let info = vk::SubmitInfo::default()
            .push_next(&mut timeline)
            .wait_semaphores(semaphores)
            .wait_dst_stage_mask(&stages)
            .command_buffers(slice::from_ref(&slot.commands))
            .signal_semaphores(semaphores);
        unsafe {
            (device.reset_fences(&[slot.fence]))
                .map_err(|e| format!("resetting a Vulkan fence failed: {e}"))?;
            lock(context, self.gpu.family, 0);
            let result = device.queue_submit(self.queue, &[info], slot.fence);
            unlock(context, self.gpu.family, 0);
            result.map_err(|e| format!("submitting Vulkan commands failed: {e}"))?;
        }
        slot.is_pending = true;
        if let Some((cursor, _)) = &mut self.cursor {
            cursor.mark_copied();
        }
        for (id, value) in signaled.into_iter().enumerate() {
            frame.sem_value[id] = value;
            frame.layout[id] = vk::ImageLayout::GENERAL;
            frame.access[id] = vk::AccessFlags::SHADER_WRITE;
            frame.queue_family[id] = self.gpu.family;
        }
        Ok(())
    }
}

impl Drop for Graphics {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            let _ = Self::wait(&self.gpu, slot);
        }
        let device = &self.gpu.device;
        unsafe {
            for slot in &self.slots {
                device.destroy_fence(slot.fence, None);
            }
            device.destroy_command_pool(self.pool, None);
            for view in self.planes {
                device.destroy_image_view(view, None);
            }
        }
    }
}

/// One with both planes, or one for each
fn count_images(frame: &AVVkFrame) -> Result<usize, String> {
    let count = (frame.img.iter())
        .take_while(|image| **image != vk::Image::null())
        .count();
    (1..=2)
        .contains(&count)
        .then_some(count)
        .ok_or_else(|| format!("FFmpeg's Vulkan frame has {count} images"))
}

pub struct VulkanConverter {
    params: ConverterParams,
    /// The GPU of the capture, empty for any
    node: String,
    /// Gone before the device is
    graphics: Option<Graphics>,
    is_ten_bit: bool,
    frame: Option<ffmpeg::Frame>,
    frames: Option<ffmpeg::Buffer>,
}

impl VulkanConverter {
    pub fn new(params: ConverterParams, node: &str) -> Self {
        Self {
            params,
            node: node.to_owned(),
            graphics: None,
            is_ten_bit: false,
            frame: None,
            frames: None,
        }
    }

    fn try_convert(&mut self, image: &LinuxImage) -> Result<(), String> {
        let graphics = self.graphics.as_mut().ok_or("not initialized")?;
        let frame = self.frame.as_mut().ok_or("no frame")?;
        let frames = self.frames.as_ref().ok_or("no frames")?;
        let params = &self.params;
        let slot = graphics.load(params, image)?;

        let cursor = match &image.content {
            Content::Surface(content) => content.cursor.as_ref(),
            _ => None,
        };
        let is_surface = matches!(image.content, Content::Surface(_));
        let [scale_x, scale_y] = [
            frame.width as f32 / params.size.0 as f32,
            frame.height as f32 / params.size.1 as f32,
        ];
        let scale = |x: i32, y: i32| [(x as f32 * scale_x) as i32, (y as f32 * scale_y) as i32];
        let constants = PushConstants {
            matrix: params.color.get_matrix(true),
            luma_range: [1.0, 0.0],
            chroma_range: [1.0, 0.0],
            source_offset: if is_surface {
                [params.offset.0, params.offset.1]
            } else {
                [0, 0]
            },
            source_size: [params.size.0, params.size.1],
            size: [frame.width, frame.height],
            cursor_position: cursor.map_or([0; 2], |cursor| {
                scale(cursor.x - params.offset.0, cursor.y - params.offset.1)
            }),
            cursor_size: cursor.map_or([0; 2], |cursor| {
                scale(cursor.width as i32, cursor.height as i32)
            }),
            is_y_inverted: 0,
        };

        unsafe {
            let frames = (*frames.as_ptr()).data.cast::<sys::AVHWFramesContext>();
            let vulkan = &*(*frames).hwctx.cast::<AVVulkanFramesContext>();
            let target = frame.data[0].cast::<AVVkFrame>();
            let (Some(lock), Some(unlock)) = (vulkan.lock_frame, vulkan.unlock_frame) else {
                return Err("FFmpeg can't synchronize its Vulkan frames".into());
            };
            if target.is_null() {
                return Err("FFmpeg's Vulkan frame is empty".into());
            }
            lock(frames, target);
            let result = (graphics.load_target(&*target, self.is_ten_bit))
                .and_then(|()| graphics.record(slot, &*target, &constants))
                .and_then(|()| graphics.submit(slot, &mut *target, (*frames).device_ctx));
            unlock(frames, target);
            result
        }
    }
}

impl Converter for VulkanConverter {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let image: &dyn std::any::Any = image;
        self.try_convert(image.downcast_ref()?)
            .inspect_err(|e| error!("Vulkan Video: {e}"))
            .ok()
            .map(|()| Converted::default())
    }
}

impl AvcodecConverter for VulkanConverter {
    fn create_device_context(
        &mut self,
        _derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer> {
        if self.node.is_empty() {
            create_device_context(&super::get_render_device(), false)
        } else {
            create_device_context(&self.node, true)
        }
    }

    fn init_frames_context(&mut self, frames: &mut sys::AVHWFramesContext) {
        frames.initial_pool_size = 4;
        let vulkan = unsafe { &mut *frames.hwctx.cast::<AVVulkanFramesContext>() };
        vulkan.tiling = vk::ImageTiling::OPTIMAL;
        vulkan.usage = vk::ImageUsageFlags::STORAGE
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR;
    }

    fn init_codec_options(
        &mut self,
        context: &mut sys::AVCodecContext,
        _options: &mut *mut sys::AVDictionary,
    ) {
        const RATE_CONTROL_VBR: c_int = 4;

        // A minimum of the target rate keeps VBR from using less for simple frames, and what
        // piles up is spent on complex ones that get far too large
        if settings::get().video.vk.rc_mode == RATE_CONTROL_VBR {
            context.rc_min_rate = 0;
        }
    }

    fn set_frame(&mut self, frame: ffmpeg::Frame, frames: Option<&ffmpeg::Buffer>) -> bool {
        let Some((frame, format)) = prepare_frame(frame, frames) else {
            return false;
        };
        self.is_ten_bit = format == sys::AV_PIX_FMT_P010LE;
        self.frames =
            frames.and_then(|frames| unsafe { ffmpeg::Buffer::reference(frames.as_ptr()) });
        self.frame = Some(frame);
        let Some(frames) = &self.frames else {
            return false;
        };
        self.graphics = unsafe {
            let frames = &*(*frames.as_ptr()).data.cast::<sys::AVHWFramesContext>();
            Graphics::new(&*(*frames.device_ctx).hwctx.cast())
        }
        .inspect_err(|e| error!("Vulkan Video: {e}"))
        .ok();
        self.graphics.is_some()
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        self.frame.as_mut().expect("set before")
    }
}
