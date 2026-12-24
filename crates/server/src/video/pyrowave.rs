//! Streams PyroWave, where every frame is intra coded: there are no IDR requests or references,
//! and a bitrate only changes the size of the next frames

use std::sync::Arc;
use std::time::{Duration, Instant};

use log::error;

use super::backend::{Color, Image, PyrowaveEncoder, PyrowaveFrame, PyrowaveParams};
use super::capture::{Subscription, TEARDOWN};
use super::client::Packet;
use super::detail_fec::{DetailFec, Parity};
use super::session::get_hdr_metadata;
use super::source::OpenDisplay;
use super::stream::Stream;
use crate::settings;

/// Dropped with the lock of the other encoders' teardown
struct Encoder(Option<Box<dyn PyrowaveEncoder>>);

impl Drop for Encoder {
    fn drop(&mut self) {
        let _teardown = TEARDOWN.lock();
        self.0 = None;
    }
}

/// Encodes until the display is opened again, false to end the stream
pub fn run(stream: &mut Stream, subscription: &Subscription, opened: &OpenDisplay) -> bool {
    let display = &*opened.display;
    let client = stream.client.clone();
    let request = &stream.request;
    let config = &request.stream;
    let color = Color::select(request, display.is_hdr() || config.has_rtx_hdr);
    let mut hdr_mode = Some(get_hdr_metadata(display, request, color));
    color.log("pyrowave");
    client.publish_touch_port(opened, config, true);

    let settings = settings::get();
    let critical_fec_percentage = settings.stream.pyrowave_critical_fec_percentage;
    let params = PyrowaveParams {
        width: config.width,
        height: config.height,
        is_yuv444: config.is_yuv444,
        color,
        has_rtx_hdr: config.has_rtx_hdr,
        framerate: config.framerate,
        bitrate_kbps: config.bitrate_kbps,
        is_length_prefixed: request.is_length_prefixed,
        packet_size: request.packet_size,
        critical_fec_percentage,
        min_parity_shards: request.min_parity_shards,
    };
    // What audio and control take of the client's bitrate
    let maximum_kbps = if request.client_bitrate_kbps > 0 {
        request.client_bitrate_kbps
    } else {
        config.bitrate_kbps
    };
    let reserved_kbps = (maximum_kbps - config.bitrate_kbps).max(0);
    // Each frame repairs what was lost of the last one, so they are repeated at the full rate
    let mut framerate = f64::from(config.framerate.max(1));
    if settings.video.minimum_fps_target > 0.0 {
        framerate = framerate.min(settings.video.minimum_fps_target);
    }
    let idle_wait = Duration::from_secs_f64(1.0 / framerate);
    let mut detail_fec = (critical_fec_percentage > 0 && !request.is_length_prefixed)
        .then(|| DetailFec::new(config.framerate));

    let mut encoder = Encoder(display.create_pyrowave_encoder(&params));
    let Some(encoder) = encoder.0.as_mut() else {
        error!(
            "PyroWave: could not create the encoder for {}x{}",
            params.width, params.height
        );
        return false;
    };
    // Until the first picture, for the client to see that the stream is alive
    let image = display
        .create_image()
        .and_then(|mut image| display.fill_placeholder(&mut *image).then_some(image));
    let Some(image) = image else {
        error!("PyroWave: could not allocate the initial frame");
        return false;
    };
    let mut image: Arc<dyn Image> = image.into();
    let mut data = Vec::new();
    loop {
        client.publish_touch_port(opened, &stream.request.stream, false);
        let is_reopening = subscription.is_reopening();
        if client.is_shut_down() || !subscription.frames.is_running() || is_reopening {
            return is_reopening && !client.is_shut_down() && subscription.frames.is_running();
        }
        if let Some(kbps) = client.take_bitrate() {
            let kbps = kbps.clamp(0, maximum_kbps.max(0));
            stream.request.client_bitrate_kbps = kbps;
            stream.request.stream.bitrate_kbps = (kbps - reserved_kbps).max(0);
            encoder.set_bitrate(stream.request.stream.bitrate_kbps);
        }
        client.take_idr_request();
        client.take_invalidation();

        let (mut captured_at, mut processed_at) = (None, None);
        if let Some(frame) = subscription.frames.take(idle_wait) {
            if !frame.is_placeholder {
                (captured_at, processed_at) = (frame.captured_at, frame.processed_at);
            }
            image = frame.image;
        } else if !subscription.frames.is_running() {
            return false;
        }
        client.publish_touch_port(opened, &stream.request.stream, false);

        let started = Instant::now();
        encoder.start_frame(started);
        let critical_bytes = match encoder.encode(&image, &mut data) {
            PyrowaveFrame::Encoded { critical_bytes } => critical_bytes,
            PyrowaveFrame::Skipped => continue,
            PyrowaveFrame::Failed => {
                error!("PyroWave: encoding failed; ending the video stream");
                return false;
            }
        };
        // Before the first frame it's for
        if let Some(mode) = hdr_mode.take() {
            stream.set_hdr_mode(mode);
        }
        stream.update_rtx_hdr_peak();
        let bitrate = stream.request.stream.bitrate_kbps;
        let parity = detail_fec
            .as_mut()
            .map_or_else(Parity::default, |fec| fec.observe(&data, started, bitrate));
        let packet = Packet {
            captured_at,
            processed_at,
            critical_bytes,
            detail_fec_percentage: parity.percentage,
            wire_budget: parity.wire_budget,
            ..Packet::new(std::mem::take(&mut data), stream.frame, true)
        };
        stream.frame += 1;
        client.send(packet, true);
        #[cfg(windows)]
        crate::host_tuning::enable_mouse_keys();
    }
}
