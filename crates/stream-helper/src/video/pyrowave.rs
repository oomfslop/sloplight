use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{null, null_mut};

use ffmpeg_sys_next::*;
use moonlight_common::*;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFArray, CFRetained};
use objc2_core_video::*;
use objc2_metal::*;
use objc2_system_configuration::{SCNetworkInterface, kSCNetworkInterfaceTypeEthernet};

use super::Frame;

#[repr(C)]
struct DeviceCreateInfo {
    mtl_device: *mut c_void,
    message_callback: Option<unsafe extern "C" fn(*mut c_void, *const c_char)>,
    message_userdata: *mut c_void,
}

#[repr(C)]
struct DecoderCreateInfo {
    device: *mut c_void,
    width: c_int,
    height: c_int,
    chroma: c_int,
}

#[repr(C)]
struct GpuBuffers {
    planes: [*mut c_void; 3],
}

const PYROWAVE_SUCCESS: c_int = 0;

unsafe extern "C" {
    fn pyrowave_result_to_string(result: c_int) -> *const c_char;
    fn pyrowave_device_is_supported(mtl_device: *mut c_void) -> bool;
    fn pyrowave_device_create(info: *const DeviceCreateInfo, device: *mut *mut c_void) -> c_int;
    fn pyrowave_device_destroy(device: *mut c_void);
    fn pyrowave_decoder_create(info: *const DecoderCreateInfo, decoder: *mut *mut c_void) -> c_int;
    fn pyrowave_decoder_destroy(decoder: *mut c_void);
    fn pyrowave_decoder_clear(decoder: *mut c_void);
    fn pyrowave_decoder_push_packet(decoder: *mut c_void, data: *const c_void, size: usize) -> c_int;
    fn pyrowave_decoder_decode_is_ready(decoder: *mut c_void, allow_partial_frame: bool) -> bool;
    fn pyrowave_decoder_decode_is_ready_with_sideband(
        decoder: *mut c_void,
        allow_partial_frame: bool,
        num_pristine_bands: c_int,
        minimum_packet_ratio: f32,
        active_block_mask: *const u32,
        word_count: usize,
    ) -> bool;
    fn pyrowave_decoder_decode_gpu_buffer(decoder: *mut c_void, command_buffer: *mut c_void, buffers: *const GpuBuffers) -> c_int;
}

fn get_result_text(result: c_int) -> String {
    unsafe { CStr::from_ptr(pyrowave_result_to_string(result)) }.to_string_lossy().into_owned()
}

unsafe extern "C" fn log_pyrowave_message(_: *mut c_void, msg: *const c_char) {
    warn!("PyroWave: {}", unsafe { CStr::from_ptr(msg) }.to_string_lossy());
}

fn read_word(data: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap())
}

/// Decodes record-framed PyroWave frames (see server/docs/pyrowave-protocol.md) with the upstream Metal decoder into
/// IOSurface-backed planar CVPixelBuffers, handed out as AV_PIX_FMT_VIDEOTOOLBOX frames
pub struct PyroWaveDecoder {
    metal_device: Retained<ProtocolObject<dyn MTLDevice>>,
    command_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    frames_context: *mut AVBufferRef,
    device: *mut c_void,
    decoder: *mut c_void,
}

// SAFETY: Metal devices and queues are thread-safe; the PyroWave objects and the
// frames context are used by one thread at a time
unsafe impl Send for PyroWaveDecoder {}

impl Drop for PyroWaveDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.decoder.is_null() {
                pyrowave_decoder_destroy(self.decoder);
            }
            if !self.device.is_null() {
                pyrowave_device_destroy(self.device);
            }
            av_buffer_unref(&mut self.frames_context);
        }
    }
}

impl PyroWaveDecoder {
    pub fn new(width: c_int, height: c_int) -> Option<PyroWaveDecoder> {
        autoreleasepool(|_| {
            let Some(metal_device) =
                MTLCreateSystemDefaultDevice().filter(|d| unsafe { pyrowave_device_is_supported(Retained::as_ptr(d).cast_mut().cast()) })
            else {
                error!("PyroWave needs an Apple silicon GPU");
                return None;
            };
            let command_queue = metal_device.newCommandQueue()?;
            let mut decoder = PyroWaveDecoder {
                metal_device,
                command_queue,
                frames_context: null_mut(),
                device: null_mut(),
                decoder: null_mut(),
            };

            let device_info = DeviceCreateInfo {
                mtl_device: Retained::as_ptr(&decoder.metal_device).cast_mut().cast(),
                message_callback: Some(log_pyrowave_message),
                message_userdata: null_mut(),
            };
            let result = unsafe { pyrowave_device_create(&device_info, &mut decoder.device) };
            if result != PYROWAVE_SUCCESS {
                error!("pyrowave_device_create() failed: {}", get_result_text(result));
                return None;
            }

            // PYROWAVE_CHROMA_SUBSAMPLING_420
            let decoder_info = DecoderCreateInfo { device: decoder.device, width, height, chroma: 0 };
            let result = unsafe { pyrowave_decoder_create(&decoder_info, &mut decoder.decoder) };
            if result != PYROWAVE_SUCCESS {
                error!("pyrowave_decoder_create() failed: {}", get_result_text(result));
                return None;
            }

            let mut device_context = null_mut();
            let err = unsafe {
                av_hwdevice_ctx_create(&mut device_context, AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX, null(), null_mut(), 0)
            };
            if err < 0 {
                error!("av_hwdevice_ctx_create() failed: {err}");
                return None;
            }
            decoder.frames_context = unsafe { av_hwframe_ctx_alloc(device_context) };
            unsafe { av_buffer_unref(&mut device_context) };
            let frames_context = unsafe { decoder.frames_context.as_ref()?.data.cast::<AVHWFramesContext>().as_mut()? };
            frames_context.format = AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX;
            frames_context.sw_format = AVPixelFormat::AV_PIX_FMT_YUV420P;
            frames_context.width = width;
            frames_context.height = height;
            let err = unsafe { av_hwframe_ctx_init(decoder.frames_context) };
            if err < 0 {
                error!("av_hwframe_ctx_init() failed: {err}");
                return None;
            }
            Some(decoder)
        })
    }

    /// `data` is du's buffers back to back. A frame that lost packets is decoded
    /// when its critical packets arrived; returns false if it can't be.
    pub fn decode(&mut self, data: &[u8], du: &DecodeUnit, frame: &mut Frame) -> bool {
        autoreleasepool(|_| {
            // Clearing per frame keeps the 3-bit sequence counter from discarding
            // frames after several consecutive drops
            unsafe { pyrowave_decoder_clear(self.decoder) };
            let Some(partial) = self.push_records(data, du) else { return false };
            // A lost block can't be told from an all-zero one that was never sent, so the
            // decoder's own pristine-band check doesn't apply; missing blocks decode as zeros
            let ready = unsafe {
                if partial {
                    pyrowave_decoder_decode_is_ready_with_sideband(self.decoder, true, 0, 0.0, null(), 0)
                } else {
                    pyrowave_decoder_decode_is_ready(self.decoder, false)
                }
            };
            if !ready || unsafe { av_hwframe_get_buffer(self.frames_context, frame.as_ptr(), 0) } < 0 {
                return false;
            }

            let pixel_buffer = unsafe { &*frame.data[3].cast::<CVPixelBuffer>() };
            let surface = CVPixelBufferGetIOSurface(Some(pixel_buffer));
            let planes: Option<Vec<_>> = (0..3)
                .map(|i| {
                    let desc = unsafe {
                        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                            MTLPixelFormat::R8Unorm,
                            CVPixelBufferGetWidthOfPlane(pixel_buffer, i),
                            CVPixelBufferGetHeightOfPlane(pixel_buffer, i),
                            false,
                        )
                    };
                    desc.setUsage(MTLTextureUsage::ShaderWrite | MTLTextureUsage::ShaderRead);
                    desc.setStorageMode(MTLStorageMode::Shared);
                    self.metal_device.newTextureWithDescriptor_iosurface_plane(&desc, surface.as_deref()?, i)
                })
                .collect();
            let command_buffer = self.command_queue.commandBuffer();
            let decoded = match (&planes, &command_buffer) {
                (Some(planes), Some(command_buffer)) => {
                    let buffers = GpuBuffers { planes: [0, 1, 2].map(|i| Retained::as_ptr(&planes[i]).cast_mut().cast()) };
                    unsafe { pyrowave_decoder_decode_gpu_buffer(self.decoder, Retained::as_ptr(command_buffer).cast_mut().cast(), &buffers) == PYROWAVE_SUCCESS }
                }
                _ => false,
            };
            let Some(command_buffer) = command_buffer.filter(|_| decoded) else { return false };

            // The renderer samples the planes on another queue, so the decode must be done first
            command_buffer.commit();
            command_buffer.waitUntilCompleted();

            frame.chroma_location = AVChromaLocation::AVCHROMA_LOC_CENTER;
            true
        })
    }

    /// Returns whether the frame is partial, or None if it can't be decoded
    fn push_records(&mut self, data: &[u8], du: &DecodeUnit) -> Option<bool> {
        let size = data.len();
        let mut lost = Vec::new();
        let mut record_starts = Vec::new();
        let mut offset = 0;
        let mut entry = du.buffer_list;
        let mut index = 0;
        while let Some(e) = unsafe { entry.as_ref() } {
            if e.buffer_type == BUFFER_TYPE_LOST {
                // Without the critical prefix (or its count) the coarsest level may be gone
                if index < du.pyrowave_critical_packets as usize || du.pyrowave_critical_packets == 0 {
                    return None;
                }
                lost.push(offset..offset + e.length as usize);
            } else if e.buffer_type == BUFFER_TYPE_RECORD_START {
                record_starts.push(offset);
            }
            offset += e.length as usize;
            entry = e.next;
            index += 1;
        }
        let partial = !lost.is_empty();
        if offset != size || (!partial && size % 4 != 0) {
            return None;
        }

        // Queries move forward only, so both lists are walked once
        let mut lost = lost.into_iter().peekable();
        let mut overlaps_lost = |begin: usize, end: usize| {
            while lost.next_if(|range| range.end <= begin).is_some() {}
            lost.peek().is_some_and(|range| range.start < end)
        };
        let mut record_starts = record_starts.into_iter().peekable();
        let mut get_next_record_start = |after: usize| {
            while record_starts.next_if(|&start| start <= after).is_some() {}
            record_starts.peek().copied().unwrap_or(size)
        };
        let decoder = self.decoder;
        let push_run = |run: &[u8]| {
            run.is_empty() || unsafe { pyrowave_decoder_push_packet(decoder, run.as_ptr().cast(), run.len()) } == PYROWAVE_SUCCESS
        };

        let (mut run_start, mut pos) = (0, 0);
        while pos < size {
            let mut record_size = 0;
            let mut padding = false;
            let mut valid = size - pos >= 8 && !overlaps_lost(pos, pos + 8);
            if valid {
                let word = read_word(data, pos);
                // Vibeshine pads frames with 0xFFFFFFFF, N, then N zero words
                if word == 0xFFFF_FFFF {
                    padding = true;
                    record_size = 8 + 4 * read_word(data, pos + 4) as usize;
                } else if word & 0x8000_0000 != 0 {
                    // Sequence header
                    record_size = 8;
                } else {
                    // Block header: payload_words (including the header) in bits 16-27
                    record_size = ((word >> 16) & 0xFFF) as usize * 4;
                    valid = record_size >= 8;
                }
                valid = valid && record_size <= size - pos;
            }

            if !valid {
                if !partial {
                    return None;
                }
                // The record's end is unknown: resume where the host flagged a record start
                if !push_run(&data[run_start..pos]) {
                    return None;
                }
                pos = get_next_record_start(pos);
                run_start = pos;
            } else if padding || overlaps_lost(pos, pos + record_size) {
                if !push_run(&data[run_start..pos]) {
                    return None;
                }
                pos += record_size;
                run_start = pos;
            } else {
                pos += record_size;
            }
        }
        push_run(&data[run_start..pos]).then_some(partial)
    }
}

fn is_ethernet_interface(name: &str) -> bool {
    // SCNetworkInterfaceCopyAll() returns an array of SCNetworkInterfaceRef
    let interfaces = unsafe { CFRetained::cast_unchecked::<CFArray<SCNetworkInterface>>(SCNetworkInterface::all()) };
    interfaces
        .iter()
        .find(|interface| interface.bsd_name().is_some_and(|bsd_name| bsd_name.to_string() == name))
        .and_then(|interface| interface.interface_type())
        .is_some_and(|kind| *kind == *unsafe { kSCNetworkInterfaceTypeEthernet })
}

/// 0 unless the route to address leaves through wired Ethernet
pub fn get_routed_wired_link_mbps(address: &str) -> c_int {
    let Some((local, _)) = crate::network::get_local_address_to_host(address, 47998) else { return 0 };
    let Some(name) = if_addrs::get_if_addrs().ok().and_then(|nics| nics.into_iter().find(|nic| nic.ip() == local)).map(|nic| nic.name)
    else {
        return 0;
    };
    if !is_ethernet_interface(&name) {
        return 0;
    }

    // getifaddrs() only exposes the 32-bit if_data, which can't hold 10 GbE
    let Ok(c_name) = std::ffi::CString::new(name) else { return 0 };
    let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, index as c_int];
    let mut length = 0;
    if index == 0 || unsafe { libc::sysctl(mib.as_mut_ptr(), 6, null_mut(), &mut length, null_mut(), 0) } != 0 {
        return 0;
    }
    let mut messages = vec![0u8; length];
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 6, messages.as_mut_ptr().cast(), &mut length, null_mut(), 0) } != 0 {
        return 0;
    }
    let mut pos = 0;
    while pos + size_of::<libc::if_msghdr>() <= length {
        let header = unsafe { messages.as_ptr().add(pos).cast::<libc::if_msghdr>().read_unaligned() };
        if header.ifm_msglen == 0 {
            break;
        }
        if header.ifm_type as c_int == libc::RTM_IFINFO2 && pos + size_of::<libc::if_msghdr2>() <= length {
            let header = unsafe { messages.as_ptr().add(pos).cast::<libc::if_msghdr2>().read_unaligned() };
            return (header.ifm_data.ifi_baudrate / 1_000_000) as c_int;
        }
        pos += header.ifm_msglen as usize;
    }
    0
}
