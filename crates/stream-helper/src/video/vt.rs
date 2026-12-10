use std::sync::OnceLock;

use moonlight_common::*;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFData, CFRetained};
use objc2_foundation::ns_string;
use objc2_metal::{MTLDevice, MTLGPUFamily};

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;
}

pub fn is_hardware_decode_supported(video_format: i32) -> bool {
    let codec_type = if video_format & VIDEO_FORMAT_MASK_H264 != 0 {
        *b"avc1"
    } else if video_format & VIDEO_FORMAT_MASK_H265 != 0 {
        *b"hvc1"
    } else {
        *b"av01"
    };
    unsafe { VTIsHardwareDecodeSupported(u32::from_be_bytes(codec_type)) != 0 }
}

pub fn is_apple_silicon() -> bool {
    static IS_ARM: OnceLock<bool> = OnceLock::new();
    *IS_ARM.get_or_init(|| {
        let mut cpu_type: u32 = 0;
        let mut size = size_of::<u32>();
        let err = unsafe {
            libc::sysctlbyname(c"hw.cputype".as_ptr(), (&raw mut cpu_type).cast(), &mut size, std::ptr::null_mut(), 0)
        };
        if err != 0 {
            warn!("sysctlbyname(hw.cputype) failed: {err}");
            return false;
        }
        // Apple Silicon Macs have CPU_ARCH_ABI64 set, so we need to mask that off.
        // For some reason, 64-bit Intel Macs don't seem to have CPU_ARCH_ABI64 set.
        cpu_type & !0xff00_0000 == 12
    })
}

pub fn check_decoder_capabilities(device: &ProtocolObject<dyn MTLDevice>, video_format: i32) -> bool {
    if video_format & VIDEO_FORMAT_MASK_H264 != 0 {
        if !is_hardware_decode_supported(video_format) {
            warn!("No HW accelerated H.264 decode via VT");
            return false;
        }
    } else if video_format & VIDEO_FORMAT_MASK_H265 != 0 {
        if !is_hardware_decode_supported(video_format) {
            warn!("No HW accelerated HEVC decode via VT");
            return false;
        }

        // HEVC Main10 requires more extensive checks because there's no
        // simple API to check for Main10 hardware decoding, and if we don't
        // have it, we'll silently get software decoding with horrible performance.
        if video_format == VIDEO_FORMAT_H265_MAIN10 {
            // Exclude all GPUs earlier than macOSGPUFamily2
            // https://developer.apple.com/documentation/metal/mtlfeatureset/mtlfeatureset_macos_gpufamily2_v1
            if !device.supportsFamily(MTLGPUFamily::Mac2) {
                warn!("No HEVC Main10 support on macOS GPUFamily1 GPUs");
                return false;
            }
            let name = device.name();
            if name.containsString(ns_string!("Intel")) {
                // 500-series Intel GPUs are Skylake and don't support Main10 hardware decoding
                if name.containsString(ns_string!(" 5")) {
                    warn!("No HEVC Main10 support on Skylake iGPU");
                    return false;
                }
            } else if name.containsString(ns_string!("AMD")) {
                // FirePro D, M200, and M300 series GPUs don't support Main10 hardware decoding
                if name.containsString(ns_string!("FirePro D"))
                    || name.containsString(ns_string!(" M2"))
                    || name.containsString(ns_string!(" M3"))
                {
                    warn!("No HEVC Main10 support on AMD GPUs until Polaris");
                    return false;
                }
            }
        }
    } else if video_format & VIDEO_FORMAT_MASK_AV1 != 0 {
        // 10-bit is part of the Main profile for AV1, so it will always
        // be present on hardware that supports 8-bit.
        if !is_hardware_decode_supported(video_format) {
            warn!("No HW accelerated AV1 decode via VT");
            return false;
        }
    }
    true
}

/// The host's HDR metadata in the big-endian layouts of the CoreVideo attachments
#[derive(Default)]
pub struct HdrMetadata {
    pub mastering_display_color_volume: Option<CFRetained<CFData>>,
    pub content_light_level_info: Option<CFRetained<CFData>>,
}

impl HdrMetadata {
    pub fn get(enabled: bool) -> HdrMetadata {
        let mut metadata = HdrMetadata::default();
        let mut hdr: SsHdrMetadata = unsafe { std::mem::zeroed() };
        if !enabled || !unsafe { LiGetHdrMetadata(&mut hdr) } {
            return metadata;
        }
        if hdr.display_primaries[0].x != 0 && hdr.max_display_luminance != 0 {
            let mut mdcv = Vec::with_capacity(24);
            // mdcv is in GBR order while SS_HDR_METADATA is in RGB order
            for p in [hdr.display_primaries[1], hdr.display_primaries[2], hdr.display_primaries[0], hdr.white_point] {
                mdcv.extend(p.x.to_be_bytes());
                mdcv.extend(p.y.to_be_bytes());
            }
            // These luminance values are in 10000ths of a nit
            mdcv.extend((hdr.max_display_luminance as u32 * 10000).to_be_bytes());
            mdcv.extend((hdr.min_display_luminance as u32).to_be_bytes());
            metadata.mastering_display_color_volume = Some(CFData::from_bytes(&mdcv));
        }
        if hdr.max_content_light_level != 0 && hdr.max_frame_average_light_level != 0 {
            let cll = [hdr.max_content_light_level.to_be_bytes(), hdr.max_frame_average_light_level.to_be_bytes()].concat();
            metadata.content_light_level_info = Some(CFData::from_bytes(&cll));
        }
        metadata
    }
}
