//! What the Vulkan converters have in common

use std::ffi::CStr;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::{ptr, slice};

use ash::{ext, khr, vk};
use log::error;

use super::dmabuf::{self, IMPLICIT_MODIFIER};
use super::snapshot::SnapshotDevice;
use crate::linux_capture::{Cursor, Surface};

const COLOR: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

/// Pixels in memory
pub const BGRA: (vk::Format, vk::ComponentMapping) = (
    vk::Format::B8G8R8A8_UNORM,
    vk::ComponentMapping {
        r: vk::ComponentSwizzle::IDENTITY,
        g: vk::ComponentSwizzle::IDENTITY,
        b: vk::ComponentSwizzle::IDENTITY,
        a: vk::ComponentSwizzle::IDENTITY,
    },
);

/// The loader, None if it isn't installed
pub fn get_entry() -> Option<&'static ash::Entry> {
    static ENTRY: OnceLock<Option<ash::Entry>> = OnceLock::new();
    ENTRY
        .get_or_init(|| {
            unsafe { ash::Entry::load() }
                .inspect_err(|e| error!("Couldn't load Vulkan: {e}"))
                .ok()
        })
        .as_ref()
}

/// How a physical device is known elsewhere
pub struct Identity {
    pub name: String,
    pub uuid: [u8; vk::UUID_SIZE],
    pub vendor: u32,
    pub kind: vk::PhysicalDeviceType,
    drm: vk::PhysicalDeviceDrmPropertiesEXT<'static>,
}

impl Identity {
    /// # Safety
    /// The device is of the instance
    pub unsafe fn read(instance: &ash::Instance, device: vk::PhysicalDevice) -> Self {
        let mut id = vk::PhysicalDeviceIDProperties::default();
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceProperties2::default()
            .push_next(&mut id)
            .push_next(&mut drm);
        unsafe { instance.get_physical_device_properties2(device, &mut properties) };
        let properties = properties.properties;
        drm.p_next = ptr::null_mut();
        Self {
            name: properties
                .device_name_as_c_str()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            uuid: id.device_uuid,
            vendor: properties.vendor_id,
            kind: properties.device_type,
            drm,
        }
    }

    /// Whether it has the primary or render node with that number
    pub fn has_node(&self, number: libc::dev_t) -> bool {
        let number = (
            i64::from(libc::major(number)),
            i64::from(libc::minor(number)),
        );
        let drm = &self.drm;
        (drm.has_render != 0 && number == (drm.render_major, drm.render_minor))
            || (drm.has_primary != 0 && number == (drm.primary_major, drm.primary_minor))
    }

    pub fn get_render_node(&self) -> Option<String> {
        (self.drm.has_render != 0).then(|| format!("/dev/dri/renderD{}", self.drm.render_minor))
    }
}

/// The number of a DRM node
pub fn get_node_number(path: &str) -> Option<libc::dev_t> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let metadata = Path::new(path).metadata().ok()?;
    metadata
        .file_type()
        .is_char_device()
        .then(|| metadata.rdev())
}

pub struct Gpu {
    /// Whether to destroy it
    is_owned: bool,
    pub instance: ash::Instance,
    pub device: ash::Device,
    pub physical: vk::PhysicalDevice,
    /// The queue family that converts
    pub family: u32,
    pub identity: Identity,
    /// What owns the surfaces of the compositor
    external_family: u32,
    /// None if it can't import surfaces
    memory_fd: Option<khr::external_memory_fd::Device>,
    memory: vk::PhysicalDeviceMemoryProperties,
}

impl Gpu {
    /// # Safety
    /// These are the extensions of the device, which outlives this unless it's owned
    pub unsafe fn new(
        instance: ash::Instance,
        physical: vk::PhysicalDevice,
        device: ash::Device,
        family: u32,
        extensions: &[&CStr],
        is_owned: bool,
    ) -> Self {
        let can_import = [
            khr::external_memory_fd::NAME,
            ext::image_drm_format_modifier::NAME,
        ]
        .iter()
        .all(|name| extensions.contains(name));
        Self {
            is_owned,
            identity: unsafe { Identity::read(&instance, physical) },
            external_family: if extensions.contains(&ext::queue_family_foreign::NAME) {
                vk::QUEUE_FAMILY_FOREIGN_EXT
            } else {
                vk::QUEUE_FAMILY_EXTERNAL
            },
            memory_fd: can_import.then(|| khr::external_memory_fd::Device::new(&instance, &device)),
            memory: unsafe { instance.get_physical_device_memory_properties(physical) },
            instance,
            device,
            physical,
            family,
        }
    }

    /// `allows_others` takes any that is compatible if none has the properties
    pub fn find_memory_type(
        &self,
        compatible: u32,
        properties: vk::MemoryPropertyFlags,
        allows_others: bool,
    ) -> Result<u32, String> {
        let is_compatible = |id: &usize| compatible & (1 << id) != 0;
        let types = &self.memory.memory_types[..self.memory.memory_type_count as usize];
        (0..types.len())
            .filter(is_compatible)
            .find(|id| types[*id].property_flags.contains(properties))
            .or_else(|| {
                (0..types.len())
                    .find(is_compatible)
                    .filter(|_| allows_others)
            })
            .map(|id| id as u32)
            .ok_or_else(|| "no compatible Vulkan memory type".into())
    }

    /// How many planes images of the modifier have, and how many modifiers the format supports
    fn get_plane_count(&self, format: vk::Format, modifier: u64) -> (Option<u32>, usize) {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        let get = |properties: &mut vk::FormatProperties2| unsafe {
            self.instance
                .get_physical_device_format_properties2(self.physical, format, properties);
        };
        get(&mut properties);
        let mut modifiers = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            list.drm_format_modifier_count as usize
        ];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut modifiers);
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        get(&mut properties);
        let count = list.drm_format_modifier_count as usize;
        let planes = (modifiers.iter().take(count))
            .find(|properties| properties.drm_format_modifier == modifier)
            .map(|properties| properties.drm_format_modifier_plane_count);
        (planes, count)
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.is_owned {
            unsafe { self.device.destroy_device(None) };
        }
    }
}

/// The format and channels to sample, None for unknown formats
pub fn get_format(fourcc: u32) -> Option<(vk::Format, vk::ComponentMapping)> {
    use vk::ComponentSwizzle as Swizzle;

    let map = |[r, g, b, a]: [Swizzle; 4]| vk::ComponentMapping { r, g, b, a };
    let identity = vk::ComponentMapping::default();
    let swapped = map([Swizzle::B, Swizzle::G, Swizzle::R, Swizzle::A]);
    Some(match &fourcc.to_le_bytes() {
        b"XR24" | b"AR24" => (vk::Format::B8G8R8A8_UNORM, identity),
        b"XB24" | b"AB24" => (vk::Format::R8G8B8A8_UNORM, identity),
        // Alpha comes first in memory
        b"RA24" => (
            vk::Format::R8G8B8A8_UNORM,
            map([Swizzle::A, Swizzle::B, Swizzle::G, Swizzle::R]),
        ),
        b"BA24" => (
            vk::Format::R8G8B8A8_UNORM,
            map([Swizzle::G, Swizzle::B, Swizzle::A, Swizzle::R]),
        ),
        b"XR30" | b"AR30" => (vk::Format::A2R10G10B10_UNORM_PACK32, identity),
        b"XB30" | b"AB30" => (vk::Format::A2B10G10R10_UNORM_PACK32, identity),
        b"XB48" | b"AB48" => (vk::Format::R16G16B16A16_UNORM, identity),
        b"XR48" | b"AR48" => (vk::Format::R16G16B16A16_UNORM, swapped),
        b"XB4H" | b"AB4H" => (vk::Format::R16G16B16A16_SFLOAT, identity),
        b"XR4H" | b"AR4H" => (vk::Format::R16G16B16A16_SFLOAT, swapped),
        _ => return None,
    })
}

pub struct Buffer {
    gpu: Arc<Gpu>,
    pub raw: vk::Buffer,
    pub memory: vk::DeviceMemory,
    /// Of the memory
    pub allocated_size: u64,
}

impl Buffer {
    pub const HOST: vk::MemoryPropertyFlags = vk::MemoryPropertyFlags::from_raw(
        vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
            | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw(),
    );

    /// `exported` lets other APIs import the memory, None for none
    pub fn new(
        gpu: &Arc<Gpu>,
        size: usize,
        usage: vk::BufferUsageFlags,
        properties: vk::MemoryPropertyFlags,
        exported: Option<vk::ExternalMemoryHandleTypeFlags>,
    ) -> Result<Self, String> {
        let describe = |e| format!("allocating a Vulkan buffer failed: {e}");
        let device = &gpu.device;
        let mut external = vk::ExternalMemoryBufferCreateInfo::default();
        let mut info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(usage);
        if let Some(kind) = exported {
            external.handle_types = kind;
            info = info.push_next(&mut external);
        }
        unsafe {
            let mut buffer = Self {
                gpu: gpu.clone(),
                raw: device.create_buffer(&info, None).map_err(describe)?,
                memory: vk::DeviceMemory::null(),
                allocated_size: 0,
            };
            let requirements = device.get_buffer_memory_requirements(buffer.raw);
            buffer.allocated_size = requirements.size;
            let kind = gpu.find_memory_type(
                requirements.memory_type_bits,
                properties,
                !properties.contains(vk::MemoryPropertyFlags::HOST_VISIBLE),
            )?;
            let mut export = vk::ExportMemoryAllocateInfo::default();
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer.raw);
            let mut info = vk::MemoryAllocateInfo::default()
                .allocation_size(requirements.size)
                .memory_type_index(kind);
            if let Some(kind) = exported {
                export.handle_types = kind;
                info = info.push_next(&mut export).push_next(&mut dedicated);
            }
            buffer.memory = device.allocate_memory(&info, None).map_err(describe)?;
            device
                .bind_buffer_memory(buffer.raw, buffer.memory, 0)
                .map_err(describe)?;
            Ok(buffer)
        }
    }

    /// Writes to memory of the host that the GPU doesn't use
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), String> {
        if offset + data.len() as u64 > self.allocated_size {
            return Err("the Vulkan buffer is too small".into());
        }
        let device = &self.gpu.device;
        unsafe {
            let mapped = device
                .map_memory(self.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .map_err(|e| format!("mapping a Vulkan buffer failed: {e}"))?
                .cast::<u8>();
            ptr::copy_nonoverlapping(data.as_ptr(), mapped.add(offset as usize), data.len());
            device.unmap_memory(self.memory);
        }
        Ok(())
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe {
            self.gpu.device.destroy_buffer(self.raw, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

enum Origin {
    /// Belongs to the compositor between uses
    Surface,
    /// Has the pixels, `row_length` pixels apart, until they are copied
    Upload {
        pixels: Buffer,
        row_length: u32,
        is_copied: bool,
    },
    /// For compute shaders to write
    Storage,
}

/// An image for compute shaders
pub struct Texture {
    gpu: Arc<Gpu>,
    pub image: vk::Image,
    memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub size: (u32, u32),
    pub format: vk::Format,
    origin: Origin,
}

impl Texture {
    fn create(gpu: &Arc<Gpu>, info: &vk::ImageCreateInfo, origin: Origin) -> Result<Self, String> {
        let image = unsafe { gpu.device.create_image(info, None) }
            .map_err(|e| format!("creating a Vulkan image failed: {e}"))?;
        Ok(Self {
            gpu: gpu.clone(),
            image,
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            size: (info.extent.width, info.extent.height),
            format: info.format,
            origin,
        })
    }

    fn allocate(&mut self) -> Result<(), String> {
        let describe = |e| format!("allocating a Vulkan image failed: {e}");
        let device = &self.gpu.device;
        unsafe {
            let requirements = device.get_image_memory_requirements(self.image);
            let kind = self.gpu.find_memory_type(
                requirements.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                true,
            )?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(requirements.size)
                .memory_type_index(kind);
            self.memory = device.allocate_memory(&info, None).map_err(describe)?;
            device
                .bind_image_memory(self.image, self.memory, 0)
                .map_err(describe)
        }
    }

    fn create_view(&mut self, components: vk::ComponentMapping) -> Result<(), String> {
        let info = vk::ImageViewCreateInfo::default()
            .image(self.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(self.format)
            .components(components)
            .subresource_range(COLOR);
        self.view = unsafe { self.gpu.device.create_image_view(&info, None) }
            .map_err(|e| format!("creating a Vulkan image view failed: {e}"))?;
        Ok(())
    }

    fn get_info(format: vk::Format, (width, height): (u32, u32)) -> vk::ImageCreateInfo<'static> {
        vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
    }

    /// Has undefined pixels in an undefined layout
    pub fn new_storage(
        gpu: &Arc<Gpu>,
        size: (u32, u32),
        format: vk::Format,
    ) -> Result<Self, String> {
        let info = Self::get_info(format, size)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::SAMPLED);
        let mut texture = Self::create(gpu, &info, Origin::Storage)?;
        texture.allocate()?;
        texture.create_view(vk::ComponentMapping::default())?;
        Ok(texture)
    }

    /// Has these pixels once [`Self::record_acquire`] ran. Rows are `row_pitch` bytes apart, a
    /// multiple of the size of a pixel.
    pub fn upload(
        gpu: &Arc<Gpu>,
        pixels: &[u8],
        size: (u32, u32),
        row_pitch: usize,
        (format, components): (vk::Format, vk::ComponentMapping),
    ) -> Result<Self, String> {
        let pixel_size = match format {
            vk::Format::R16G16B16A16_UNORM | vk::Format::R16G16B16A16_SFLOAT => 8,
            _ => 4,
        };
        let row_size = size.0 as usize * pixel_size;
        let is_valid = row_size != 0
            && size.1 != 0
            && row_pitch >= row_size
            && row_pitch.is_multiple_of(pixel_size)
            && pixels.len() >= row_pitch * (size.1 as usize - 1) + row_size;
        if !is_valid {
            return Err(format!(
                "{} bytes with rows of {row_pitch} aren't {}x{} pixels",
                pixels.len(),
                size.0,
                size.1
            ));
        }
        let usage = vk::BufferUsageFlags::TRANSFER_SRC;
        let staging = Buffer::new(gpu, pixels.len(), usage, Buffer::HOST, None)?;
        staging.write(0, pixels)?;
        let info = Self::get_info(format, size)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED);
        let origin = Origin::Upload {
            pixels: staging,
            row_length: (row_pitch / pixel_size) as u32,
            is_copied: false,
        };
        let mut texture = Self::create(gpu, &info, origin)?;
        texture.allocate()?;
        texture.create_view(components)?;
        Ok(texture)
    }

    /// The pixels of a cursor, transparent for none
    pub fn upload_cursor(gpu: &Arc<Gpu>, cursor: Option<&Cursor>) -> Result<Self, String> {
        let (pixels, size) = match cursor {
            Some(cursor) => (&*cursor.pixels, (cursor.source_width, cursor.source_height)),
            None => (&[0; 4][..], (1, 1)),
        };
        Self::upload(gpu, pixels, size, size.0 as usize * 4, BGRA)
    }

    /// Imports a surface the producer is done with
    fn import(gpu: &Arc<Gpu>, surface: &Surface, guesses_linear: bool) -> Result<Self, String> {
        const DMA_BUF: vk::ExternalMemoryHandleTypeFlags =
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

        let reject = |reason: String| {
            let Identity { name, vendor, .. } = &gpu.identity;
            let node = gpu.identity.get_render_node();
            format!(
                "{reason} (gpu=\"{name}\", vendor={vendor:#x}, node={}, {})",
                node.as_deref().unwrap_or("none"),
                dmabuf::describe(surface)
            )
        };
        let device = &gpu.device;
        let Some(memory_fd) = &gpu.memory_fd else {
            return Err(reject("the GPU can't import DMA-BUFs".into()));
        };
        let Some((format, components)) = get_format(surface.fourcc) else {
            return Err(reject("unsupported capture format".into()));
        };
        let Some(fd) = &surface.planes[0].fd else {
            return Err(reject("the capture has no DMA-BUF".into()));
        };
        if surface.width == 0 || surface.height == 0 || surface.planes[0].pitch == 0 {
            return Err(reject("invalid DMA-BUF layout".into()));
        }
        let modifier = surface.modifier;
        let mut layouts = Vec::new();
        if modifier != IMPLICIT_MODIFIER {
            // Surfaces can have more planes than Vulkan needs, with metadata
            let (count, known) = gpu.get_plane_count(format, modifier);
            let count = match count {
                Some(count @ 1..=4) => count as usize,
                Some(count) => return Err(reject(format!("the modifier needs {count} planes"))),
                None => {
                    return Err(reject(format!(
                        "the modifier isn't one of the {known} supported"
                    )));
                }
            };
            for plane in &surface.planes[..count] {
                // One allocation is bound to the image
                let is_same = (plane.fd.as_ref()).is_some_and(|plane| {
                    let identity = dmabuf::get_identity(fd.as_raw_fd());
                    identity.is_some() && identity == dmabuf::get_identity(plane.as_raw_fd())
                });
                if !is_same {
                    return Err(reject(format!(
                        "the {count} planes are missing or not of one allocation"
                    )));
                }
                layouts.push(vk::SubresourceLayout {
                    offset: plane.offset.into(),
                    row_pitch: plane.pitch.into(),
                    ..Default::default()
                });
            }
        } else if surface.requires_direct_import || !guesses_linear {
            return Err(reject("the layout of the DMA-BUF is unknown".into()));
        }

        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMA_BUF);
        let mut drm = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let mut info = Self::get_info(format, (surface.width, surface.height))
            .usage(vk::ImageUsageFlags::SAMPLED)
            .tiling(vk::ImageTiling::LINEAR)
            .push_next(&mut external);
        if !layouts.is_empty() {
            info = info
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .push_next(&mut drm);
        }
        let mut texture = Self::create(gpu, &info, Origin::Surface).map_err(reject)?;
        let describe = |e| reject(format!("importing the DMA-BUF failed: {e}"));
        unsafe {
            let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
            memory_fd
                .get_memory_fd_properties(DMA_BUF, fd.as_raw_fd(), &mut fd_properties)
                .map_err(describe)?;
            let requirements = device.get_image_memory_requirements(texture.image);
            let kind = gpu.find_memory_type(
                requirements.memory_type_bits & fd_properties.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                true,
            )?;
            // Vulkan takes it over if it succeeds
            let fd = fd
                .try_clone()
                .map_err(|e| format!("duplicating the DMA-BUF failed: {e}"))?;
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(DMA_BUF)
                .fd(fd.as_raw_fd());
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(texture.image);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(requirements.size)
                .memory_type_index(kind)
                .push_next(&mut import)
                .push_next(&mut dedicated);
            texture.memory = device.allocate_memory(&info, None).map_err(describe)?;
            let _ = fd.into_raw_fd();
            device
                .bind_image_memory(texture.image, texture.memory, 0)
                .map_err(describe)?;
        }
        texture.create_view(components)?;
        Ok(texture)
    }

    /// Imports a surface or uses a copy. The next call with these snapshots overwrites it.
    /// `guesses_linear` imports surfaces of an unknown layout as linear.
    pub fn load(
        gpu: &Arc<Gpu>,
        surface: &Surface,
        snapshots: &mut SnapshotDevice,
        node: Option<&str>,
        guesses_linear: bool,
    ) -> Result<Self, String> {
        if !dmabuf::wait_for_producer(surface) {
            return Err("the producer of the capture didn't finish".into());
        }
        let mut reason = match Self::import(gpu, surface, guesses_linear) {
            Ok(texture) => return Ok(texture),
            Err(reason) => reason,
        };
        let mut copy = None;
        if let Some(node) = node {
            snapshots.copy(Path::new(node), surface, &mut |surface| {
                match Self::import(gpu, surface, guesses_linear) {
                    Ok(texture) => copy = Some(texture),
                    Err(e) => reason = format!("{reason}; {e}"),
                }
                copy.is_some()
            });
        }
        if let Some(copy) = copy {
            return Ok(copy);
        }
        let format = get_format(surface.fourcc).ok_or("unsupported capture format")?;
        let size = (surface.width, surface.height);
        dmabuf::read_pixels(surface)
            .map_err(str::to_owned)
            .and_then(|pixels| {
                let row_pitch = size.0 as usize * dmabuf::get_pixel_size(surface.fourcc);
                Self::upload(gpu, &pixels, size, row_pitch, format)
            })
            .map_err(|e| format!("{reason}; {e}"))
    }

    /// Makes it readable for compute shaders
    ///
    /// # Safety
    /// The command buffer records, and the texture outlives it
    pub unsafe fn record_acquire(&self, commands: vk::CommandBuffer) {
        let device = &self.gpu.device;
        let barrier = vk::ImageMemoryBarrier2::default()
            .image(self.image)
            .subresource_range(COLOR)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
        let record = |barrier| {
            let info =
                vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&barrier));
            unsafe { device.cmd_pipeline_barrier2(commands, &info) };
        };
        let read = barrier
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let Origin::Upload {
            pixels,
            row_length,
            is_copied,
        } = &self.origin
        else {
            record(
                read.old_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(self.gpu.external_family)
                    .dst_queue_family_index(self.gpu.family),
            );
            return;
        };
        if *is_copied {
            return;
        }
        record(
            barrier
                .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL),
        );
        let region = vk::BufferImageCopy::default()
            .buffer_row_length(*row_length)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                layer_count: 1,
                ..Default::default()
            })
            .image_extent(vk::Extent3D {
                width: self.size.0,
                height: self.size.1,
                depth: 1,
            });
        unsafe {
            device.cmd_copy_buffer_to_image(
                commands,
                pixels.raw,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }
        record(
            read.src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL),
        );
    }

    /// Gives a surface back to the compositor
    ///
    /// # Safety
    /// See [`Self::record_acquire`], which has to be recorded before
    pub unsafe fn record_release(&self, commands: vk::CommandBuffer) {
        if !matches!(self.origin, Origin::Surface) {
            return;
        }
        let barrier = vk::ImageMemoryBarrier2::default()
            .image(self.image)
            .subresource_range(COLOR)
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(self.gpu.family)
            .dst_queue_family_index(self.gpu.external_family);
        let info = vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&barrier));
        unsafe { self.gpu.device.cmd_pipeline_barrier2(commands, &info) };
    }

    /// Its pixels don't have to be copied again. Called once the commands were submitted.
    pub fn mark_copied(&mut self) {
        if let Origin::Upload { is_copied, .. } = &mut self.origin {
            *is_copied = true;
        }
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        let device = &self.gpu.device;
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// A compute shader with one descriptor set per submission
pub struct Pipeline {
    gpu: Arc<Gpu>,
    set_layout: vk::DescriptorSetLayout,
    pub layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    pub sets: Vec<vk::DescriptorSet>,
    pub sampler: vk::Sampler,
}

impl Pipeline {
    pub fn new(
        gpu: &Arc<Gpu>,
        shader: &[u8],
        bindings: &[vk::DescriptorType],
        push_constant_size: u32,
        set_count: u32,
    ) -> Result<Self, String> {
        let code = ash::util::read_spv(&mut std::io::Cursor::new(shader))
            .map_err(|e| format!("reading the conversion shader failed: {e}"))?;
        let device = &gpu.device;
        let mut pipeline = Self {
            gpu: gpu.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            pool: vk::DescriptorPool::null(),
            sets: Vec::new(),
            sampler: vk::Sampler::null(),
        };
        let describe = |e| format!("creating the conversion pipeline failed: {e}");
        unsafe {
            let layouts: Vec<_> = (bindings.iter().zip(0..))
                .map(|(kind, id)| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(id)
                        .descriptor_type(*kind)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::COMPUTE)
                })
                .collect();
            let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&layouts);
            pipeline.set_layout = device
                .create_descriptor_set_layout(&info, None)
                .map_err(describe)?;
            let range = vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::COMPUTE,
                offset: 0,
                size: push_constant_size,
            };
            let ranges = if push_constant_size == 0 {
                &[]
            } else {
                slice::from_ref(&range)
            };
            let info = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(slice::from_ref(&pipeline.set_layout))
                .push_constant_ranges(ranges);
            pipeline.layout = device
                .create_pipeline_layout(&info, None)
                .map_err(describe)?;

            let info = vk::ShaderModuleCreateInfo::default().code(&code);
            let module = device.create_shader_module(&info, None).map_err(describe)?;
            const MAIN: &CStr = c"main";
            let info = vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(module)
                        .name(MAIN),
                )
                .layout(pipeline.layout);
            let created = device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            device.destroy_shader_module(module, None);
            pipeline.pipeline = created.map_err(|(_, e)| describe(e))?[0];

            let sizes: Vec<_> = (bindings.iter())
                .map(|kind| vk::DescriptorPoolSize {
                    ty: *kind,
                    descriptor_count: set_count,
                })
                .collect();
            let info = vk::DescriptorPoolCreateInfo::default()
                .max_sets(set_count)
                .pool_sizes(&sizes);
            pipeline.pool = device
                .create_descriptor_pool(&info, None)
                .map_err(describe)?;
            let layouts = vec![pipeline.set_layout; set_count as usize];
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(pipeline.pool)
                .set_layouts(&layouts);
            pipeline.sets = device.allocate_descriptor_sets(&info).map_err(describe)?;

            let info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE);
            pipeline.sampler = device.create_sampler(&info, None).map_err(describe)?;
        }
        Ok(pipeline)
    }

    /// Points a binding of the set to a texture to sample
    ///
    /// # Safety
    /// The set isn't in use
    pub unsafe fn bind_texture(&self, set: usize, binding: u32, texture: &Texture) {
        let info = vk::DescriptorImageInfo {
            sampler: self.sampler,
            image_view: texture.view,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        };
        let kind = vk::DescriptorType::COMBINED_IMAGE_SAMPLER;
        unsafe { self.bind_image(set, binding, kind, info) };
    }

    /// Points a binding of the set to an image to write
    ///
    /// # Safety
    /// The set isn't in use
    pub unsafe fn bind_storage(&self, set: usize, binding: u32, view: vk::ImageView) {
        let info = vk::DescriptorImageInfo {
            sampler: vk::Sampler::null(),
            image_view: view,
            image_layout: vk::ImageLayout::GENERAL,
        };
        unsafe { self.bind_image(set, binding, vk::DescriptorType::STORAGE_IMAGE, info) };
    }

    /// Points a binding of the set to a part of a buffer
    ///
    /// # Safety
    /// The set isn't in use
    pub unsafe fn bind_buffer(
        &self,
        set: usize,
        binding: u32,
        kind: vk::DescriptorType,
        (buffer, offset, range): (&Buffer, u64, u64),
    ) {
        let info = vk::DescriptorBufferInfo {
            buffer: buffer.raw,
            offset,
            range,
        };
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.sets[set])
            .dst_binding(binding)
            .descriptor_type(kind)
            .buffer_info(slice::from_ref(&info));
        unsafe { self.gpu.device.update_descriptor_sets(&[write], &[]) };
    }

    unsafe fn bind_image(
        &self,
        set: usize,
        binding: u32,
        kind: vk::DescriptorType,
        info: vk::DescriptorImageInfo,
    ) {
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.sets[set])
            .dst_binding(binding)
            .descriptor_type(kind)
            .image_info(slice::from_ref(&info));
        unsafe { self.gpu.device.update_descriptor_sets(&[write], &[]) };
    }

    /// Runs it with groups of 16x16 pixels
    ///
    /// # Safety
    /// The command buffer records, and the set has all bindings
    pub unsafe fn record(&self, commands: vk::CommandBuffer, set: usize, size: (u32, u32)) {
        let device = &self.gpu.device;
        unsafe {
            device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::COMPUTE,
                self.layout,
                0,
                &[self.sets[set]],
                &[],
            );
            device.cmd_dispatch(commands, size.0.div_ceil(16), size.1.div_ceil(16), 1);
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let device = &self.gpu.device;
        unsafe {
            device.destroy_sampler(self.sampler, None);
            device.destroy_descriptor_pool(self.pool, None);
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}
