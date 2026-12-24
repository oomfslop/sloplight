//! The colors a stream is encoded in

use log::{error, info};

use super::backend::{Color, Colorspace};
use super::ffmpeg::sys;
use super::request::Request;

impl Color {
    pub fn select(request: &Request, is_hdr_display: bool) -> Self {
        let stream = &request.stream;
        let is_hdr = stream.is_ten_bit
            && is_hdr_display
            && !stream.prefers_ten_bit_sdr
            && !stream.forces_sdr;
        let mut colorspace = match request.csc_mode >> 1 {
            _ if is_hdr => Colorspace::Bt2020,
            0 => Colorspace::Rec601,
            1 => Colorspace::Rec709,
            2 => Colorspace::Bt2020Sdr,
            _ => {
                error!("Unknown video colorspace in csc, falling back to Rec. 709");
                Colorspace::Rec709
            }
        };
        if colorspace == Colorspace::Bt2020Sdr && !stream.is_ten_bit {
            error!("BT.2020 SDR colorspace expects 10-bit color depth, falling back to Rec. 709");
            colorspace = Colorspace::Rec709;
        }
        Self {
            colorspace,
            is_full_range: request.csc_mode & 1 != 0,
            bit_depth: if stream.is_ten_bit { 10 } else { 8 },
        }
    }

    pub fn is_hdr(self) -> bool {
        self.colorspace == Colorspace::Bt2020
    }

    pub fn log(self, encoder: &str) {
        info!("Creating encoder [{encoder}]");
        info!(
            "Color coding: {}",
            match self.colorspace {
                Colorspace::Bt2020 => "HDR (Rec. 2020 + SMPTE 2084 PQ)",
                Colorspace::Rec601 => "SDR (Rec. 601)",
                Colorspace::Rec709 => "SDR (Rec. 709)",
                Colorspace::Bt2020Sdr => "SDR (Rec. 2020)",
            }
        );
        info!("Color depth: {}-bit", self.bit_depth);
        info!(
            "Color range: {}",
            if self.is_full_range { "JPEG" } else { "MPEG" }
        );
    }

    pub fn to_ffmpeg(self) -> FfmpegColor {
        let (primaries, transfer, matrix, coefficients) = match self.colorspace {
            Colorspace::Rec601 => (
                sys::AVCOL_PRI_SMPTE170M,
                sys::AVCOL_TRC_SMPTE170M,
                sys::AVCOL_SPC_SMPTE170M,
                sys::SWS_CS_SMPTE170M,
            ),
            Colorspace::Rec709 => (
                sys::AVCOL_PRI_BT709,
                sys::AVCOL_TRC_BT709,
                sys::AVCOL_SPC_BT709,
                sys::SWS_CS_ITU709,
            ),
            Colorspace::Bt2020Sdr => (
                sys::AVCOL_PRI_BT2020,
                sys::AVCOL_TRC_BT2020_10,
                sys::AVCOL_SPC_BT2020_NCL,
                sys::SWS_CS_BT2020,
            ),
            Colorspace::Bt2020 => (
                sys::AVCOL_PRI_BT2020,
                sys::AVCOL_TRC_SMPTE2084,
                sys::AVCOL_SPC_BT2020_NCL,
                sys::SWS_CS_BT2020,
            ),
        };
        FfmpegColor {
            primaries,
            transfer,
            matrix,
            range: if self.is_full_range {
                sys::AVCOL_RANGE_JPEG
            } else {
                sys::AVCOL_RANGE_MPEG
            },
            coefficients,
        }
    }
}

pub struct FfmpegColor {
    pub primaries: sys::AVColorPrimaries,
    pub transfer: sys::AVColorTransferCharacteristic,
    pub matrix: sys::AVColorSpace,
    pub range: sys::AVColorRange,
    /// Of swscale
    pub coefficients: i32,
}
