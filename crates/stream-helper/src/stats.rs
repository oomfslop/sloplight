use std::fmt::Write;
use std::sync::{LazyLock, Mutex};

use moonlight_common::*;

#[derive(Default, Clone, Copy)]
pub struct VideoStats {
    pub received_frames: u32,
    pub decoded_frames: u32,
    pub rendered_frames: u32,
    pub total_frames: u32,
    pub network_dropped_frames: u32,
    pub pacer_dropped_frames: u32,
    pub min_host_processing_latency: u16,
    pub max_host_processing_latency: u16,
    pub total_host_processing_latency: u32,
    pub frames_with_host_processing_latency: u32,
    pub total_reassembly_time_us: u64,
    pub total_submit_time_us: u64,
    pub total_decode_time_us: u64,
    pub total_pacer_time_us: u64,
    pub total_render_time_us: u64,
    pub last_rtt: u32,
    pub last_rtt_variance: u32,
    pub total_fps: f64,
    pub received_fps: f64,
    pub decoded_fps: f64,
    pub rendered_fps: f64,
    pub measurement_start_us: u64,
}

/// The current one-second window (decoder and presenter both count into it),
/// the one before it, and the whole stream so far
#[derive(Default)]
pub struct StatsWindows {
    pub active: VideoStats,
    pub last: VideoStats,
    pub global: VideoStats,
}

pub static VIDEO_STATS: LazyLock<Mutex<StatsWindows>> = LazyLock::new(Default::default);

impl VideoStats {
    pub fn add_to(&self, dst: &mut VideoStats) {
        dst.received_frames += self.received_frames;
        dst.decoded_frames += self.decoded_frames;
        dst.rendered_frames += self.rendered_frames;
        dst.total_frames += self.total_frames;
        dst.network_dropped_frames += self.network_dropped_frames;
        dst.pacer_dropped_frames += self.pacer_dropped_frames;
        dst.total_reassembly_time_us += self.total_reassembly_time_us;
        dst.total_submit_time_us += self.total_submit_time_us;
        dst.total_decode_time_us += self.total_decode_time_us;
        dst.total_pacer_time_us += self.total_pacer_time_us;
        dst.total_render_time_us += self.total_render_time_us;

        if dst.min_host_processing_latency == 0 {
            dst.min_host_processing_latency = self.min_host_processing_latency;
        } else if self.min_host_processing_latency != 0 {
            dst.min_host_processing_latency = dst.min_host_processing_latency.min(self.min_host_processing_latency);
        }
        dst.max_host_processing_latency = dst.max_host_processing_latency.max(self.max_host_processing_latency);
        dst.total_host_processing_latency += self.total_host_processing_latency;
        dst.frames_with_host_processing_latency += self.frames_with_host_processing_latency;

        if !unsafe { LiGetEstimatedRttInfo(&mut dst.last_rtt, &mut dst.last_rtt_variance) } {
            dst.last_rtt = 0;
            dst.last_rtt_variance = 0;
        }

        if dst.measurement_start_us == 0 {
            dst.measurement_start_us = self.measurement_start_us;
        }
        let secs = (LiGetMicroseconds() - dst.measurement_start_us) as f64 / 1_000_000.0;
        dst.total_fps = dst.total_frames as f64 / secs;
        dst.received_fps = dst.received_frames as f64 / secs;
        dst.decoded_fps = dst.decoded_frames as f64 / secs;
        dst.rendered_fps = dst.rendered_frames as f64 / secs;
    }

    pub fn to_text(&self, video_format: i32, width: i32, height: i32) -> String {
        let hdr = || if LiGetCurrentHostDisplayHdrMode() { "HDR" } else { "SDR" };
        let codec = match video_format {
            VIDEO_FORMAT_H264 => "H.264".into(),
            VIDEO_FORMAT_PYROWAVE => "PyroWave".into(),
            VIDEO_FORMAT_H264_HIGH8_444 => "H.264 4:4:4".into(),
            VIDEO_FORMAT_H265 => "HEVC".into(),
            VIDEO_FORMAT_H265_REXT8_444 => "HEVC 4:4:4".into(),
            VIDEO_FORMAT_H265_MAIN10 => format!("HEVC 10-bit {}", hdr()),
            VIDEO_FORMAT_H265_REXT10_444 => format!("HEVC 10-bit {} 4:4:4", hdr()),
            VIDEO_FORMAT_AV1_MAIN8 => "AV1".into(),
            VIDEO_FORMAT_AV1_HIGH8_444 => "AV1 4:4:4".into(),
            VIDEO_FORMAT_AV1_MAIN10 => format!("AV1 10-bit {}", hdr()),
            VIDEO_FORMAT_AV1_HIGH10_444 => format!("AV1 10-bit {} 4:4:4", hdr()),
            _ => "UNKNOWN".into(),
        };

        let mut text = String::new();
        if self.received_fps > 0.0 {
            let _ = write!(
                text,
                "Video stream: {width}x{height} {:.2} FPS (Codec: {codec})\n\
                 Incoming frame rate from network: {:.2} FPS\n\
                 Decoding frame rate: {:.2} FPS\n\
                 Rendering frame rate: {:.2} FPS\n",
                self.total_fps, self.received_fps, self.decoded_fps, self.rendered_fps
            );
        }
        if self.frames_with_host_processing_latency > 0 {
            let _ = writeln!(
                text,
                "Host processing latency min/max/average: {:.1}/{:.1}/{:.1} ms",
                self.min_host_processing_latency as f32 / 10.0,
                self.max_host_processing_latency as f32 / 10.0,
                self.total_host_processing_latency as f32 / 10.0 / self.frames_with_host_processing_latency as f32
            );
        }
        if self.rendered_frames != 0 {
            let rtt = if self.last_rtt != 0 {
                format!("{} ms (variance: {} ms)", self.last_rtt, self.last_rtt_variance)
            } else {
                "N/A".into()
            };
            let _ = write!(
                text,
                "Frames dropped by your network connection: {:.2}%\n\
                 Frames dropped due to network jitter: {:.2}%\n\
                 Average network latency: {rtt}\n\
                 Average reassembly time: {:.2} ms\n\
                 Average packet submit time: {:.2} ms\n\
                 Average decoding time: {:.2} ms\n\
                 Average frame queue delay: {:.2} ms\n\
                 Average rendering time (including monitor V-sync latency): {:.2} ms\n",
                self.network_dropped_frames as f32 / self.total_frames as f32 * 100.0,
                self.pacer_dropped_frames as f32 / self.decoded_frames as f32 * 100.0,
                self.total_reassembly_time_us as f64 / 1000.0 / self.received_frames as f64,
                self.total_submit_time_us as f64 / 1000.0 / self.received_frames as f64,
                self.total_decode_time_us as f64 / 1000.0 / self.decoded_frames as f64,
                self.total_pacer_time_us as f64 / 1000.0 / self.rendered_frames as f64,
                self.total_render_time_us as f64 / 1000.0 / self.rendered_frames as f64,
            );
        }
        text
    }

    pub fn log(&self, title: &str, video_format: i32, width: i32, height: i32) {
        if self.rendered_fps > 0.0 || self.rendered_frames != 0 {
            info!("\n{title}\n------------------\n{}", self.to_text(video_format, width, height));
        }
    }
}
