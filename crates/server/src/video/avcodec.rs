//! Encoding with FFmpeg

use std::cmp::{max, min};
use std::ffi::CString;
use std::ptr;
use std::sync::Arc;
use std::time::Instant;

use log::{debug, error, info, warn};

#[cfg(windows)]
use super::amd;
use super::backend::{
    AvcodecConverter, AvcodecInput, Color, Converted, Display, HdrMetadata, Image, Rational,
    VideoFormat,
};
use super::cbs;
use super::client::{Packet, PacketData, Replacement};
use super::encoder::Encoder;
use super::ffmpeg::{self, Buffer, Context, Dictionary, Frame, describe_error, sys};
use super::request::{Request, get_exact_framerate};
use crate::settings;

const EOF: i32 = -i32::from_le_bytes(*b"EOF ");

struct Scaler(*mut sys::SwsContext);

unsafe impl Send for Scaler {}

impl Drop for Scaler {
    fn drop(&mut self) {
        unsafe { sys::sws_freeContext(self.0) };
    }
}

/// Converts images in memory on the CPU
struct SoftwareConverter {
    frame: Frame,
    /// The GPU's copy of the frame, for an encoder that needs one
    uploaded: Option<Frame>,
    /// Points to the image while it's converted
    source: Frame,
    /// The scaled image if it needs padding for its aspect ratio
    scaled: Option<Frame>,
    scaler: Scaler,
}

impl SoftwareConverter {
    fn new(
        width: i32,
        height: i32,
        mut frame: Frame,
        uploaded: Option<Frame>,
        color: Color,
    ) -> Option<Self> {
        unsafe {
            sys::av_frame_get_buffer(&mut *frame, 0);
            sys::av_frame_make_writable(&mut *frame);
            let strides: [isize; 4] = std::array::from_fn(|plane| frame.linesize[plane] as isize);
            sys::av_image_fill_black(
                frame.data.as_ptr(),
                strides.as_ptr(),
                frame.format,
                frame.color_range,
                frame.width,
                frame.height,
            );
        }
        let scale = (frame.width as f32 / width as f32).min(frame.height as f32 / height as f32);
        let scaled_width = (width as f32 * scale) as i32;
        let scaled_height = (height as f32 * scale) as i32;

        let mut source = Frame::new()?;
        source.width = width;
        source.height = height;
        source.format = sys::AV_PIX_FMT_BGR0;
        let scaled = if (scaled_width, scaled_height) == (frame.width, frame.height) {
            None
        } else {
            let mut scaled = Frame::new()?;
            scaled.width = scaled_width;
            scaled.height = scaled_height;
            scaled.format = frame.format;
            Some(scaled)
        };

        let scaler = Scaler(unsafe { sys::sws_alloc_context() });
        if scaler.0.is_null() {
            return None;
        }
        let mut options = Dictionary::new();
        for (name, value) in [
            ("srcw", width),
            ("srch", height),
            ("src_format", sys::AV_PIX_FMT_BGR0),
            ("dstw", scaled_width),
            ("dsth", scaled_height),
            ("dst_format", frame.format),
            (
                "sws_flags",
                (sys::SWS_LANCZOS | sys::SWS_ACCURATE_RND) as i32,
            ),
            ("threads", settings::get().video.min_threads),
        ] {
            options.set(name, &value.to_string());
        }
        let result = unsafe { sys::av_opt_set_dict(scaler.0.cast(), &mut options.0) };
        if result < 0 {
            error!("Failed to set SWS options: {}", describe_error(result));
            return None;
        }
        let result = unsafe { sys::sws_init_context(scaler.0, ptr::null_mut(), ptr::null_mut()) };
        if result < 0 {
            error!("Failed to initialize SWS: {}", describe_error(result));
            return None;
        }
        let color = color.to_ffmpeg();
        unsafe {
            sys::sws_setColorspaceDetails(
                scaler.0,
                sys::sws_getCoefficients(sys::SWS_CS_DEFAULT),
                0,
                sys::sws_getCoefficients(color.coefficients),
                i32::from(color.range == sys::AVCOL_RANGE_JPEG),
                0,
                1 << 16,
                1 << 16,
            );
        }
        Some(Self {
            frame,
            uploaded,
            source,
            scaled,
            scaler,
        })
    }

    fn convert(&mut self, image: &dyn Image) -> bool {
        let Some(pixels) = image.get_pixels() else {
            error!("The captured image has no pixels in memory");
            return false;
        };
        if pixels.data.len() < pixels.row_pitch * self.source.height as usize
            || pixels.row_pitch < self.source.width as usize * 4
        {
            error!("The captured image is smaller than the display");
            return false;
        }
        self.source.data[0] = pixels.data.as_ptr().cast_mut();
        self.source.linesize[0] = pixels.row_pitch as i32;
        let target = self.scaled.as_mut().unwrap_or(&mut self.frame);
        let result = unsafe { sys::sws_scale_frame(self.scaler.0, &mut **target, &*self.source) };
        self.source.data[0] = ptr::null_mut();
        if result < 0 {
            error!("Couldn't scale frame: {}", describe_error(result));
            return false;
        }
        if let Some(scaled) = &self.scaled {
            copy_to_center(scaled, &mut self.frame);
        }
        if let Some(uploaded) = &mut self.uploaded {
            let result = unsafe { sys::av_hwframe_transfer_data(&mut **uploaded, &*self.frame, 0) };
            if result < 0 {
                error!(
                    "Failed to transfer image data to hardware frame: {}",
                    describe_error(result)
                );
                return false;
            }
        }
        true
    }
}

fn copy_to_center(source: &Frame, target: &mut Frame) {
    let left = (target.width - source.width) / 2;
    let top = (target.height - source.height) / 2;
    let Some(format) = (unsafe { sys::av_pix_fmt_desc_get(source.format).as_ref() }) else {
        return;
    };
    let planes = unsafe { sys::av_pix_fmt_count_planes(source.format) };
    for plane in 0..planes as usize {
        let (shift_x, shift_y) = if plane == 0 {
            (0, 0)
        } else {
            (format.log2_chroma_w, format.log2_chroma_h)
        };
        let step = format.comp[plane].step;
        let source_stride = source.linesize[plane] as isize;
        let target_stride = target.linesize[plane] as isize;
        let offset =
            ((left >> shift_x) * step) as isize + (top >> shift_y) as isize * target_stride;
        let length = (source.width >> shift_x) as usize * step as usize;
        for row in 0..(source.height >> shift_y) as isize {
            unsafe {
                ptr::copy_nonoverlapping(
                    source.data[plane].offset(row * source_stride),
                    target.data[plane].offset(offset + row * target_stride),
                    length,
                );
            }
        }
    }
}

enum Input {
    Software(SoftwareConverter),
    Gpu(Box<dyn AvcodecConverter>),
}

pub struct AvcodecSession {
    /// Uses the input's device, so it's dropped before
    context: Context,
    input: Input,
    /// The codec whose headers have to be replaced for the colors, until they were seen
    replaces_headers: Option<VideoFormat>,
    replacements: Arc<[Replacement]>,
}

fn to_ratio(numerator: impl Into<i32>, denominator: i32) -> sys::AVRational {
    sys::AVRational {
        num: numerator.into(),
        den: denominator,
    }
}

/// Attaches the metadata to all frames from now on
fn set_hdr_metadata(frame: &mut sys::AVFrame, metadata: &HdrMetadata) {
    unsafe {
        let data =
            sys::av_frame_get_side_data(frame, sys::AV_FRAME_DATA_MASTERING_DISPLAY_METADATA);
        let mastering = match data.as_ref() {
            Some(data) => data.data.cast(),
            None => sys::av_mastering_display_metadata_create_side_data(frame),
        };
        if let Some(mastering) = mastering.as_mut() {
            for (primary, [x, y]) in mastering
                .display_primaries
                .iter_mut()
                .zip(metadata.primaries)
            {
                *primary = [to_ratio(x, 50000), to_ratio(y, 50000)];
            }
            let [x, y] = metadata.white;
            mastering.white_point = [to_ratio(x, 50000), to_ratio(y, 50000)];
            mastering.min_luminance = to_ratio(metadata.min_display_luminance, 10000);
            mastering.max_luminance = to_ratio(metadata.max_display_luminance, 1);
            mastering.has_luminance = i32::from(metadata.max_display_luminance != 0);
            mastering.has_primaries = i32::from(metadata.primaries[0][0] != 0);
        }

        let data = sys::av_frame_get_side_data(frame, sys::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL);
        let has_light_level =
            metadata.max_content_light_level != 0 || metadata.max_frame_average_light_level != 0;
        let light = match data.as_ref() {
            Some(data) => data.data.cast(),
            None if has_light_level => sys::av_content_light_metadata_create_side_data(frame),
            None => ptr::null_mut(),
        };
        if let Some(light) = light.as_mut() {
            light.MaxCLL = metadata.max_content_light_level.into();
            light.MaxFALL = metadata.max_frame_average_light_level.into();
        }
    }
}

/// Failures are logged
impl AvcodecSession {
    /// `display` is None if the codec was checked already, on another thread than the display's.
    /// `size` is that of the images.
    pub fn new(
        display: Option<&dyn Display>,
        encoder: Encoder,
        request: &Request,
        size: (i32, i32),
        mut input: AvcodecInput,
        color: Color,
        hdr_metadata: Option<&HdrMetadata>,
    ) -> Option<Self> {
        let stream = &request.stream;
        let formats = encoder.get_ffmpeg_formats()?;
        let name = encoder.get_codec(stream.format);
        let capabilities = encoder.get_capabilities(stream.format);
        if !capabilities.is_supported
            || display.is_some_and(|display| !display.is_codec_supported(name, stream))
        {
            error!("{}: {name} mode not supported", encoder.get_name());
            return None;
        }
        if stream.is_ten_bit && !capabilities.has_hdr {
            error!("{name}: dynamic range not supported");
            return None;
        }
        if stream.is_yuv444 && !capabilities.has_yuv444[usize::from(stream.is_ten_bit)] {
            error!("{name}: YUV 4:4:4 not supported");
            return None;
        }
        let codec_name = CString::new(name).ok()?;
        let codec = unsafe { sys::avcodec_find_encoder_by_name(codec_name.as_ptr()) };
        if codec.is_null() {
            error!("Couldn't open [{name}]");
            return None;
        }

        let fallback = encoder.get_fallback_options(stream.format);
        let mut is_retry = false;
        let context = loop {
            let mut context = Context::new(codec)?;
            configure(&mut context, encoder, request, color);
            context.sw_pix_fmt = formats.get_pixels(stream);
            // Has to outlive the opening
            #[cfg(windows)]
            let mut _main10_override = None;
            match &mut input {
                AvcodecInput::Memory if formats.device != sys::AV_HWDEVICE_TYPE_NONE => {
                    context.pix_fmt = formats.surface;
                    context.slices = stream.slices_per_frame;
                    attach_device(&mut context, None, &formats)?;
                }
                AvcodecInput::Memory => {
                    context.pix_fmt = context.sw_pix_fmt;
                    // Clients ask for as few slices as possible, but they are the parallelism
                    context.slices =
                        max(stream.slices_per_frame, settings::get().video.min_threads);
                }
                AvcodecInput::Gpu(converter) => {
                    context.pix_fmt = formats.surface;
                    context.slices = stream.slices_per_frame;
                    let _device = attach_device(&mut context, Some(&mut **converter), &formats)?;
                    #[cfg(windows)]
                    if encoder == Encoder::AmdFfmpeg
                        && stream.format == VideoFormat::Hevc
                        && stream.is_ten_bit
                    {
                        _main10_override = amd::override_main10_check(&mut context, &_device);
                    }
                }
            }
            context.thread_type = sys::FF_THREAD_SLICE;
            context.thread_count = context.slices;
            configure_bitrate(&mut context, encoder, request);

            let mut options = Dictionary::new();
            for (name, value) in encoder.get_options(stream) {
                options.set(name, &value);
            }
            if is_retry {
                for (name, value) in fallback {
                    options.set(name, value);
                }
            }
            if let AvcodecInput::Gpu(converter) = &mut input {
                converter.init_codec_options(&mut context, &mut options.0);
            }

            let result = unsafe { sys::avcodec_open2(&mut *context, codec, &mut options.0) };
            if result == 0 {
                break context;
            }
            if is_retry || fallback.is_empty() {
                error!("Could not open codec [{name}]: {}", describe_error(result));
                return None;
            }
            info!(
                "Retrying with fallback configuration options for [{name}] after error: {}",
                describe_error(result)
            );
            is_retry = true;
        };

        let mut frame = Frame::new()?;
        frame.format = context.pix_fmt;
        frame.width = context.width;
        frame.height = context.height;
        frame.color_range = context.color_range;
        frame.color_primaries = context.color_primaries;
        frame.color_trc = context.color_trc;
        frame.colorspace = context.colorspace;
        frame.chroma_location = context.chroma_sample_location;
        if color.is_hdr() {
            match hdr_metadata {
                Some(metadata) => set_hdr_metadata(&mut frame, metadata),
                None => warn!("No HDR metadata available to attach to the encoded stream"),
            }
        }
        let input = match input {
            AvcodecInput::Memory => {
                let (frame, uploaded) = if context.hw_frames_ctx.is_null() {
                    (frame, None)
                } else {
                    let result = unsafe {
                        sys::av_hwframe_get_buffer(context.hw_frames_ctx, &mut *frame, 0)
                    };
                    if result < 0 {
                        error!("Couldn't get a hardware frame: {}", describe_error(result));
                        return None;
                    }
                    let mut converted = Frame::new()?;
                    converted.format = context.sw_pix_fmt;
                    converted.width = context.width;
                    converted.height = context.height;
                    converted.color_range = context.color_range;
                    (converted, Some(frame))
                };
                let converter = SoftwareConverter::new(size.0, size.1, frame, uploaded, color)?;
                Input::Software(converter)
            }
            AvcodecInput::Gpu(mut converter) => {
                let frames = unsafe { Buffer::reference(context.hw_frames_ctx) };
                if !converter.set_frame(frame, frames.as_ref()) {
                    return None;
                }
                Input::Gpu(converter)
            }
        };
        Some(Self {
            context,
            input,
            replaces_headers: (!capabilities.has_vui && stream.format != VideoFormat::Av1)
                .then_some(stream.format),
            replacements: Arc::default(),
        })
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        match &mut self.input {
            Input::Software(converter) => {
                converter.uploaded.as_mut().unwrap_or(&mut converter.frame)
            }
            Input::Gpu(converter) => converter.get_frame(),
        }
    }

    pub fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        match &mut self.input {
            Input::Software(converter) => converter.convert(image).then(Converted::default),
            Input::Gpu(converter) => converter.convert(image),
        }
    }

    pub fn request_idr(&mut self) {
        let frame = self.get_frame();
        frame.pict_type = sys::AV_PICTURE_TYPE_I;
        frame.flags |= sys::AV_FRAME_FLAG_KEY;
    }

    pub fn request_normal(&mut self) {
        let frame = self.get_frame();
        frame.pict_type = sys::AV_PICTURE_TYPE_NONE;
        frame.flags &= !sys::AV_FRAME_FLAG_KEY;
    }

    pub fn set_hdr_metadata(&mut self, metadata: &HdrMetadata) {
        set_hdr_metadata(self.get_frame(), metadata);
    }

    pub fn encode(
        &mut self,
        frame_index: i64,
        captured_at: Option<Instant>,
        processed_at: Option<Instant>,
        send: &mut dyn FnMut(Packet),
    ) -> bool {
        let frame = self.get_frame();
        frame.pts = frame_index;
        let is_idr_requested = frame.flags & sys::AV_FRAME_FLAG_KEY != 0;
        let frame = ptr::from_ref(frame);
        let result = unsafe { sys::avcodec_send_frame(&mut *self.context, frame) };
        if result < 0 {
            error!(
                "Could not send a frame for encoding: {}",
                describe_error(result)
            );
            return false;
        }
        loop {
            let Some(packet) = ffmpeg::Packet::new() else {
                return false;
            };
            let result =
                unsafe { sys::avcodec_receive_packet(&mut *self.context, packet.as_ptr()) };
            if result == -libc::EAGAIN || result == EOF {
                return true;
            }
            if result < 0 {
                return false;
            }
            let (flags, pts) = unsafe { ((*packet.as_ptr()).flags, (*packet.as_ptr()).pts) };
            let is_idr = flags & sys::AV_PKT_FLAG_KEY != 0;
            if is_idr {
                debug!("Frame {frame_index}: IDR Keyframe (AV_FRAME_FLAG_KEY)");
            } else if is_idr_requested {
                error!("Encoder did not produce IDR frame when requested!");
            }
            if let Some(format) = self.replaces_headers.take() {
                let replacements = if format == VideoFormat::H264 {
                    cbs::replace_h264_headers(&self.context, &packet)
                } else {
                    cbs::replace_hevc_headers(&self.context, &packet)
                };
                self.replacements = replacements.unwrap_or_default().into();
            }
            let is_current = pts == frame_index;
            send(Packet {
                data: PacketData::Ffmpeg(packet),
                frame: pts,
                is_idr,
                replacements: self.replacements.clone(),
                captured_at: captured_at.filter(|_| is_current),
                processed_at: processed_at.filter(|_| is_current),
                ..Packet::new(Vec::new(), pts, is_idr)
            });
        }
    }
}

fn configure(context: &mut Context, encoder: Encoder, request: &Request, color: Color) {
    let stream = &request.stream;
    context.width = stream.width;
    context.height = stream.height;
    let Rational {
        numerator,
        denominator,
    } = if stream.framerate_x100 > 0 {
        get_exact_framerate(stream.framerate_x100)
    } else {
        Rational {
            numerator: stream.framerate,
            denominator: 1,
        }
    };
    context.framerate = to_ratio(numerator, denominator);
    context.time_base = to_ratio(denominator, numerator);
    context.profile = match (stream.format, stream.is_yuv444, stream.is_ten_bit) {
        (VideoFormat::Hevc, true, _) => sys::AV_PROFILE_HEVC_REXT,
        (VideoFormat::Hevc, false, true) => sys::AV_PROFILE_HEVC_MAIN_10,
        (VideoFormat::Hevc, false, false) => sys::AV_PROFILE_HEVC_MAIN,
        (VideoFormat::Av1, true, _) => sys::AV_PROFILE_AV1_HIGH,
        (VideoFormat::Av1, false, _) => sys::AV_PROFILE_AV1_MAIN,
        (_, true, _) => sys::AV_PROFILE_H264_HIGH_444_PREDICTIVE,
        (_, false, _) => sys::AV_PROFILE_H264_HIGH,
    };
    // They delay the decoder's output
    context.max_b_frames = 0;
    (context.gop_size, context.keyint_min) = encoder.get_gop();
    if stream.reference_frames != 0 {
        if encoder.get_capabilities(stream.format).has_reference_limit {
            context.refs = stream.reference_frames;
        } else {
            warn!("Client requested reference frame limit, but encoder doesn't support it!");
        }
    }
    context.flags =
        (sys::AV_CODEC_FLAG_CLOSED_GOP | i64::from(sys::AV_CODEC_FLAG_LOW_DELAY)) as i32;
    context.flags2 |= sys::AV_CODEC_FLAG2_FAST;

    let color = color.to_ffmpeg();
    context.color_range = color.range;
    context.color_primaries = color.primaries;
    context.color_trc = color.transfer;
    context.colorspace = color.matrix;
}

fn configure_bitrate(context: &mut Context, encoder: Encoder, request: &Request) {
    let stream = &request.stream;
    let limit = settings::get().video.max_bitrate;
    let mut kbps = stream.bitrate_kbps;
    if limit > 0 {
        kbps = min(kbps, limit);
    }
    let bitrate = i64::from(kbps) * 1000;
    info!("Streaming bitrate is {bitrate}");
    context.rc_max_rate = bitrate;
    context.bit_rate = bitrate;
    if encoder.needs_variable_bitrate() {
        // Different from the maximum
        context.bit_rate -= 1;
        context.strict_std_compliance = sys::FF_COMPLIANCE_UNOFFICIAL;
    } else {
        context.rc_min_rate = bitrate;
    }
    if encoder.has_rate_control_buffer() {
        let framerate = i64::from(max(stream.framerate, 1));
        let is_larger = encoder == Encoder::Software
            && (context.slices > 1 || stream.format == VideoFormat::Hevc);
        // libx264 with slices and libx265 lose much quality with the smaller one
        context.rc_buffer_size = if is_larger {
            bitrate / max(framerate * 10 / 15, 1)
        } else {
            bitrate / framerate
        } as i32;
    }
}

/// Makes the device for images that are uploaded from memory
fn create_device(kind: sys::AVHWDeviceType) -> Option<Buffer> {
    let adapter = Some(settings::get().video.adapter_name.to_bytes())
        .filter(|name| !name.is_empty())
        .filter(|_| {
            matches!(
                kind,
                sys::AV_HWDEVICE_TYPE_VAAPI | sys::AV_HWDEVICE_TYPE_VULKAN
            )
        })
        .and_then(|name| CString::new(name).ok());
    // AV_CUDA_USE_PRIMARY_CONTEXT
    let flags = i32::from(kind == sys::AV_HWDEVICE_TYPE_CUDA);
    let mut device = ptr::null_mut();
    let result = unsafe {
        sys::av_hwdevice_ctx_create(
            &mut device,
            kind,
            adapter.as_ref().map_or(ptr::null(), |name| name.as_ptr()),
            ptr::null_mut(),
            flags,
        )
    };
    if result < 0 {
        error!(
            "Failed to create the hardware device: {}",
            describe_error(result)
        );
        return None;
    }
    unsafe { Buffer::from_raw(device) }
}

/// Makes the frames on the device, which is returned
fn attach_device(
    context: &mut Context,
    converter: Option<&mut dyn AvcodecConverter>,
    formats: &super::encoder::FfmpegFormats,
) -> Option<Buffer> {
    let mut converter = converter;
    let mut device = match &mut converter {
        Some(converter) => converter.create_device_context(formats.derived)?,
        None => create_device(formats.device)?,
    };
    if let Some(derived) = formats.derived {
        let mut buffer = ptr::null_mut();
        let result = unsafe {
            sys::av_hwdevice_ctx_create_derived(&mut buffer, derived, device.as_ptr(), 0)
        };
        if result != 0 {
            error!(
                "Failed to derive device context: {}",
                describe_error(result)
            );
            return None;
        }
        device = unsafe { Buffer::from_raw(buffer) }?;
    }
    let frames = unsafe { Buffer::from_raw(sys::av_hwframe_ctx_alloc(device.as_ptr())) }?;
    let settings = unsafe { &mut *(*frames.as_ptr()).data.cast::<sys::AVHWFramesContext>() };
    settings.format = context.pix_fmt;
    settings.sw_format = context.sw_pix_fmt;
    settings.width = context.width;
    settings.height = context.height;
    settings.initial_pool_size = 0;
    if let Some(converter) = converter {
        converter.init_frames_context(settings);
    }
    let result = unsafe { sys::av_hwframe_ctx_init(frames.as_ptr()) };
    if result < 0 {
        error!("Failed to create the frames: {}", describe_error(result));
        return None;
    }
    // The codec context frees it
    context.hw_frames_ctx = frames.into_raw();
    Some(device)
}
