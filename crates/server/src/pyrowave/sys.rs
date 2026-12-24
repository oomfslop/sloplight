//! The part of PyroWave's C API the server uses, version 0.6

use std::ffi::{c_int, c_void};

use ash::vk;

pub enum RawDevice {}
pub enum RawEncoder {}
pub enum RawImage {}
pub enum RawSyncObject {}

pub const SUCCESS: c_int = 0;

pub const CHROMA_420: c_int = 0;
pub const CHROMA_444: c_int = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Luid(pub [u8; 8]);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Uuid(pub [u8; 16]);

/// Everything but the queues has to outlive the device
#[repr(C)]
pub struct DeviceCreateInfo<'a> {
    pub get_instance_proc_addr: vk::PFN_vkGetInstanceProcAddr,
    pub instance: vk::Instance,
    pub physical_device: vk::PhysicalDevice,
    pub device: vk::Device,
    pub instance_create_info: *const vk::InstanceCreateInfo<'a>,
    /// `p_next` has to start with a VkPhysicalDeviceFeatures2
    pub device_create_info: *const vk::DeviceCreateInfo<'a>,
    pub queues: *const c_void,
    pub queue_count: u32,
    pub lock_queue: Option<unsafe extern "C" fn(*mut c_void)>,
    pub unlock_queue: Option<unsafe extern "C" fn(*mut c_void)>,
    pub context: *mut c_void,
}

#[repr(C)]
pub struct SyncObjectCreateInfo {
    pub device: *mut RawDevice,
    pub external_handle: usize,
    pub handle_type: vk::ExternalSemaphoreHandleTypeFlags,
    pub semaphore_type: vk::SemaphoreType,
    pub import_flags: vk::SemaphoreImportFlags,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ImageView {
    pub image: vk::Image,
    pub width: u32,
    pub height: u32,
    pub image_format: vk::Format,
    pub view_format: vk::Format,
    pub mip_level: u32,
    pub layer: u32,
    pub aspect: vk::ImageAspectFlags,
    pub swizzle: vk::ComponentSwizzle,
    pub layout: vk::ImageLayout,
}

#[repr(C)]
pub struct ImageCreateInfo<'a> {
    pub device: *mut RawDevice,
    pub external_handle: usize,
    pub handle_type: vk::ExternalMemoryHandleTypeFlags,
    pub image_create_info: *const vk::ImageCreateInfo<'a>,
}

#[repr(C)]
pub struct EncoderCreateInfo {
    pub device: *mut RawDevice,
    pub width: c_int,
    pub height: c_int,
    pub chroma: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Packet {
    pub offset: usize,
    pub size: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SyncPoint {
    /// Null for none
    pub semaphore: vk::Semaphore,
    pub value: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExternalReference {
    pub image: *mut RawImage,
    pub queue_family_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GpuBuffers {
    pub planes: [ImageView; 3],
}

#[repr(C)]
pub struct SyncOperation {
    pub images: *const ExternalReference,
    pub image_count: usize,
    pub sync: SyncPoint,
}

#[repr(C)]
pub struct RateControl {
    pub maximum_bitstream_size: usize,
}

unsafe extern "C" {
    pub fn pyrowave_create_default_device(device: *mut *mut RawDevice) -> c_int;
    pub fn pyrowave_create_device(
        info: *const DeviceCreateInfo<'_>,
        device: *mut *mut RawDevice,
    ) -> c_int;
    pub fn pyrowave_create_device_by_compat(
        vendor_id: u32,
        device_id: u32,
        device_uuid: *const Uuid,
        driver_uuid: *const Uuid,
        device_luid: *const Luid,
        device: *mut *mut RawDevice,
    ) -> c_int;
    pub fn pyrowave_device_get_vk_device_handles(
        device: *mut RawDevice,
        instance: *mut vk::Instance,
        physical_device: *mut vk::PhysicalDevice,
        vk_device: *mut vk::Device,
    );
    pub fn pyrowave_device_set_command_buffer(device: *mut RawDevice, commands: vk::CommandBuffer);
    pub fn pyrowave_device_set_queue_type(
        device: *mut RawDevice,
        queue_flags: vk::QueueFlags,
    ) -> c_int;
    pub fn pyrowave_device_destroy(device: *mut RawDevice);

    pub fn pyrowave_sync_object_create(
        info: *const SyncObjectCreateInfo,
        sync: *mut *mut RawSyncObject,
    ) -> c_int;
    pub fn pyrowave_sync_object_get_semaphore(sync: *mut RawSyncObject) -> vk::Semaphore;
    pub fn pyrowave_sync_object_destroy(sync: *mut RawSyncObject);

    pub fn pyrowave_image_create(
        info: *const ImageCreateInfo<'_>,
        image: *mut *mut RawImage,
    ) -> c_int;
    pub fn pyrowave_image_get_image_view(
        image: *mut RawImage,
        aspect: vk::ImageAspectFlags,
        usage: vk::ImageUsageFlags,
        view: *mut ImageView,
    ) -> c_int;
    pub fn pyrowave_image_destroy(image: *mut RawImage);

    pub fn pyrowave_encoder_create(
        info: *const EncoderCreateInfo,
        encoder: *mut *mut RawEncoder,
    ) -> c_int;
    pub fn pyrowave_encoder_encode_gpu_synchronous(
        encoder: *mut RawEncoder,
        acquire: *const SyncOperation,
        release: *const SyncOperation,
        buffers: *const GpuBuffers,
        rate_control: *const RateControl,
    ) -> c_int;
    pub fn pyrowave_encoder_compute_num_packets(
        encoder: *mut RawEncoder,
        packet_boundary: usize,
        count: *mut usize,
    ) -> c_int;
    pub fn pyrowave_encoder_packetize(
        encoder: *mut RawEncoder,
        packets: *mut Packet,
        packet_boundary: usize,
        count: *mut usize,
        bitstream: *mut u8,
        size: usize,
    ) -> c_int;
    pub fn pyrowave_encoder_get_mapped_raw_bitstream(
        encoder: *mut RawEncoder,
        bitstream: *mut *const u8,
        bitstream_size: *mut usize,
        metadata: *mut *const u8,
        metadata_size: *mut usize,
    ) -> c_int;
    pub fn pyrowave_encoder_destroy(encoder: *mut RawEncoder);
}
