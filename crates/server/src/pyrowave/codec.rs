//! PyroWave's objects, destroyed when dropped

use std::ffi::c_int;
use std::ptr::{self, NonNull};

use ash::vk;

use super::sys::{
    self, DeviceCreateInfo, EncoderCreateInfo, ExternalReference, GpuBuffers, ImageCreateInfo, ImageView, Luid,
    Packet, RateControl, RawDevice, RawEncoder, RawImage, RawSyncObject, SyncObjectCreateInfo,
    SyncOperation, SyncPoint,
};
use crate::video::backend::AdapterId;

fn check(result: c_int, action: &str) -> Result<(), String> {
    let reason = match result {
        sys::SUCCESS => return Ok(()),
        1 => "timeout",
        -1 => "generic error",
        -2 => "invalid argument",
        -3 => "out of host memory",
        -4 => "out of device memory",
        -5 => "no Vulkan",
        -6 => "not implemented",
        -7 => "unsupported external handle",
        -8 => "failed external handle",
        _ => "unknown error",
    };
    Err(format!("{action}: {reason}"))
}

pub struct Device(NonNull<RawDevice>);

impl Device {
    /// On the first GPU without an adapter
    pub fn create(adapter: Option<AdapterId>) -> Result<Self, String> {
        let mut device = ptr::null_mut();
        let result = if let Some(adapter) = adapter {
            let mut luid = Luid([0; 8]);
            luid.0[..4].copy_from_slice(&adapter.low.to_ne_bytes());
            luid.0[4..].copy_from_slice(&adapter.high.to_ne_bytes());
            unsafe {
                sys::pyrowave_create_device_by_compat(
                    0,
                    0,
                    ptr::null(),
                    ptr::null(),
                    &luid,
                    &mut device,
                )
            }
        } else {
            unsafe { sys::pyrowave_create_default_device(&mut device) }
        };
        check(result, "no usable Vulkan device")?;
        NonNull::new(device)
            .map(Self)
            .ok_or_else(|| "no usable Vulkan device".into())
    }

    /// Uses the device of somebody else
    ///
    /// # Safety
    /// The handles are valid and outlive this, and no other object is used meanwhile
    pub unsafe fn borrow(info: &DeviceCreateInfo) -> Result<Self, String> {
        let mut device = ptr::null_mut();
        let action = "sharing the Vulkan device failed";
        check(
            unsafe { sys::pyrowave_create_device(info, &mut device) },
            action,
        )?;
        NonNull::new(device).map(Self).ok_or_else(|| action.into())
    }

    /// The compute queue, if there is one, stays clear of the games that keep the graphics
    /// queue busy
    pub fn prefer_compute_queue(&self) {
        unsafe { sys::pyrowave_device_set_queue_type(self.0.as_ptr(), vk::QueueFlags::COMPUTE) };
    }

    pub fn get_vulkan_handles(&self) -> (vk::Instance, vk::PhysicalDevice) {
        let (mut instance, mut gpu) = Default::default();
        unsafe {
            sys::pyrowave_device_get_vk_device_handles(
                self.0.as_ptr(),
                &mut instance,
                &mut gpu,
                ptr::null_mut(),
            );
        }
        (instance, gpu)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { sys::pyrowave_device_destroy(self.0.as_ptr()) };
    }
}

/// An imported image
pub struct Image(NonNull<RawImage>);

impl Image {
    /// Takes over the handle if it succeeds
    ///
    /// # Safety
    /// The image must be dropped before the device, and the handle be of that type
    pub unsafe fn import(
        device: &Device,
        handle: usize,
        handle_type: vk::ExternalMemoryHandleTypeFlags,
        info: &vk::ImageCreateInfo,
    ) -> Result<Self, String> {
        let info = ImageCreateInfo {
            device: device.0.as_ptr(),
            external_handle: handle,
            handle_type,
            image_create_info: info,
        };
        let mut image = ptr::null_mut();
        let action = "importing a plane into Vulkan failed";
        check(
            unsafe { sys::pyrowave_image_create(&info, &mut image) },
            action,
        )?;
        NonNull::new(image).map(Self).ok_or_else(|| action.into())
    }

    pub fn get_view(&self) -> Result<ImageView, String> {
        let mut view = ImageView::default();
        let result = unsafe {
            sys::pyrowave_image_get_image_view(
                self.0.as_ptr(),
                vk::ImageAspectFlags::COLOR,
                vk::ImageUsageFlags::SAMPLED,
                &mut view,
            )
        };
        check(result, "plane view creation failed")?;
        Ok(view)
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        unsafe { sys::pyrowave_image_destroy(self.0.as_ptr()) };
    }
}

/// An imported timeline semaphore
pub struct Timeline(NonNull<RawSyncObject>);

impl Timeline {
    /// Takes over the handle if it succeeds
    ///
    /// # Safety
    /// The timeline must be dropped before the device, and the handle be of that type
    pub unsafe fn import(
        device: &Device,
        handle: usize,
        handle_type: vk::ExternalSemaphoreHandleTypeFlags,
    ) -> Result<Self, String> {
        let info = SyncObjectCreateInfo {
            device: device.0.as_ptr(),
            external_handle: handle,
            handle_type,
            semaphore_type: vk::SemaphoreType::TIMELINE,
            import_flags: vk::SemaphoreImportFlags::empty(),
        };
        let mut sync = ptr::null_mut();
        let action = "importing the fence into Vulkan failed";
        check(
            unsafe { sys::pyrowave_sync_object_create(&info, &mut sync) },
            action,
        )?;
        NonNull::new(sync).map(Self).ok_or_else(|| action.into())
    }
}

impl Drop for Timeline {
    fn drop(&mut self) {
        unsafe { sys::pyrowave_sync_object_destroy(self.0.as_ptr()) };
    }
}

pub struct Encoder {
    raw: NonNull<RawEncoder>,
    packets: Vec<Packet>,
    bitstream: Vec<u8>,
}

impl Encoder {
    /// # Safety
    /// The encoder must be dropped before the device
    pub unsafe fn create(
        device: &Device,
        width: i32,
        height: i32,
        is_yuv444: bool,
    ) -> Result<Self, String> {
        let info = EncoderCreateInfo {
            device: device.0.as_ptr(),
            width,
            height,
            chroma: if is_yuv444 {
                sys::CHROMA_444
            } else {
                sys::CHROMA_420
            },
        };
        let mut encoder = ptr::null_mut();
        let action = "encoder creation failed";
        check(
            unsafe { sys::pyrowave_encoder_create(&info, &mut encoder) },
            action,
        )?;
        Ok(Self {
            raw: NonNull::new(encoder).ok_or(action)?,
            packets: Vec::new(),
            bitstream: Vec::new(),
        })
    }

    /// Encodes planes shared with another API once the timeline reaches the value, and waits
    /// until the GPU is done with them. `maximum_bytes` is in whole words.
    ///
    /// # Safety
    /// The images, whose views these are, and the timeline are of the device of the encoder
    pub unsafe fn encode(
        &mut self,
        images: &[Image; 3],
        views: &GpuBuffers,
        timeline: &Timeline,
        value: u64,
        maximum_bytes: usize,
    ) -> Result<(), String> {
        let references = images.each_ref().map(|image| ExternalReference {
            image: image.0.as_ptr(),
            queue_family_index: vk::QUEUE_FAMILY_EXTERNAL,
        });
        let acquire = SyncOperation {
            images: references.as_ptr(),
            image_count: references.len(),
            sync: SyncPoint {
                semaphore: unsafe { sys::pyrowave_sync_object_get_semaphore(timeline.0.as_ptr()) },
                value,
            },
        };
        let release = SyncOperation {
            sync: SyncPoint::default(),
            ..acquire
        };
        let rate_control = RateControl {
            maximum_bitstream_size: maximum_bytes,
        };
        let result = unsafe {
            sys::pyrowave_encoder_encode_gpu_synchronous(
                self.raw.as_ptr(),
                &acquire,
                &release,
                views,
                &rate_control,
            )
        };
        check(result, "encode failed")?;
        self.load_bitstream()
    }

    /// Records encoding planes in the general layout that compute shaders can sample.
    /// [`Self::load_bitstream`] can be called once the GPU is done with the commands.
    ///
    /// # Safety
    /// Device, commands and the images of the views are those of the encoder, and the commands
    /// are being recorded
    pub unsafe fn record(
        &mut self,
        device: &Device,
        commands: vk::CommandBuffer,
        views: &GpuBuffers,
        maximum_bytes: usize,
    ) -> Result<(), String> {
        let rate_control = RateControl {
            maximum_bitstream_size: maximum_bytes,
        };
        let device = device.0.as_ptr();
        let result = unsafe {
            sys::pyrowave_device_set_command_buffer(device, commands);
            let result = sys::pyrowave_encoder_encode_gpu_synchronous(
                self.raw.as_ptr(),
                ptr::null(),
                ptr::null(),
                views,
                &rate_control,
            );
            sys::pyrowave_device_set_command_buffer(device, vk::CommandBuffer::null());
            result
        };
        check(result, "encode failed")
    }

    /// Makes the encoded image available to [`Self::packetize`]
    pub fn load_bitstream(&mut self) -> Result<(), String> {
        let (mut bitstream, mut metadata) = (ptr::null(), ptr::null());
        let (mut bitstream_size, mut metadata_size) = (0, 0);
        let result = unsafe {
            sys::pyrowave_encoder_get_mapped_raw_bitstream(
                self.raw.as_ptr(),
                &mut bitstream,
                &mut bitstream_size,
                &mut metadata,
                &mut metadata_size,
            )
        };
        check(result, "reading the encoded frame failed")?;
        // The packets are its blocks and the sequence header
        let size = bitstream_size + 8;
        if self.bitstream.len() < size {
            self.bitstream.resize(size, 0);
        }
        Ok(())
    }

    /// The encoded image in packets of up to that size, or larger ones of a single block
    pub fn packetize(
        &mut self,
        boundary: usize,
    ) -> Result<impl ExactSizeIterator<Item = &[u8]>, String> {
        let mut count = 0;
        let result = unsafe {
            sys::pyrowave_encoder_compute_num_packets(self.raw.as_ptr(), boundary, &mut count)
        };
        check(result, "computing packets failed")?;
        self.packets.resize(count.max(1), Packet::default());
        let result = unsafe {
            sys::pyrowave_encoder_packetize(
                self.raw.as_ptr(),
                self.packets.as_mut_ptr(),
                boundary,
                &mut count,
                self.bitstream.as_mut_ptr(),
                self.bitstream.len(),
            )
        };
        check(result, "packetizing failed")?;
        let packets = self
            .packets
            .get(..count)
            .ok_or("packetizing failed: too many packets")?;
        let bitstream = &self.bitstream;
        Ok(packets
            .iter()
            .map(|packet| &bitstream[packet.offset..packet.offset + packet.size]))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { sys::pyrowave_encoder_destroy(self.raw.as_ptr()) };
    }
}
