//! AC-3 and E-AC-3 with FFmpeg

use std::slice;

use crate::video::ffmpeg::{Context, Frame, Packet, sys};

pub struct Dolby {
    context: Context,
    frame: Frame,
    channels: usize,
}

fn find_codec(is_eac3: bool) -> *const sys::AVCodec {
    let name = if is_eac3 { c"eac3" } else { c"ac3" };
    unsafe { sys::avcodec_find_encoder_by_name(name.as_ptr()) }
}

#[unsafe(no_mangle)]
extern "C" fn rust_audio_has_dolby(is_eac3: bool) -> bool {
    !find_codec(is_eac3).is_null()
}

impl Dolby {
    pub fn new(is_eac3: bool, bitrate: i64, channels: usize) -> Option<Self> {
        let mask = match channels {
            2 => 0x3,
            // With back instead of side channels
            6 => 0x3f,
            _ => return None,
        };
        let codec = find_codec(is_eac3);
        if codec.is_null() {
            return None;
        }
        let mut context = Context::new(codec)?;
        context.bit_rate = bitrate;
        context.sample_rate = super::SAMPLE_RATE;
        context.sample_fmt = sys::AV_SAMPLE_FMT_FLTP;
        context.time_base = sys::AVRational {
            num: 1,
            den: super::SAMPLE_RATE,
        };
        context.thread_count = 1;
        context.ch_layout.order = sys::AV_CHANNEL_ORDER_NATIVE;
        context.ch_layout.nb_channels = channels as i32;
        context.ch_layout.u.mask = mask;
        if unsafe { sys::avcodec_open2(&mut *context, codec, std::ptr::null_mut()) } < 0
            || context.frame_size != 1536
        {
            return None;
        }
        let mut frame = Frame::new()?;
        frame.format = context.sample_fmt;
        frame.sample_rate = context.sample_rate;
        frame.nb_samples = context.frame_size;
        frame.pts = 0;
        frame.ch_layout.order = sys::AV_CHANNEL_ORDER_NATIVE;
        frame.ch_layout.nb_channels = channels as i32;
        frame.ch_layout.u.mask = mask;
        (unsafe { sys::av_frame_get_buffer(&mut *frame, 0) } >= 0).then_some(Self {
            context,
            frame,
            channels,
        })
    }

    pub fn encode(&mut self, samples: &[f32], output: &mut [u8]) -> Option<usize> {
        let count = self.frame.nb_samples as usize;
        if samples.len() != count * self.channels
            || unsafe { sys::av_frame_make_writable(&mut *self.frame) } < 0
        {
            return None;
        }
        for channel in 0..self.channels {
            let plane =
                unsafe { slice::from_raw_parts_mut(self.frame.data[channel].cast::<f32>(), count) };
            let samples = samples.iter().skip(channel).step_by(self.channels);
            for (target, sample) in plane.iter_mut().zip(samples) {
                *target = *sample;
            }
        }
        let packet = Packet::new()?;
        unsafe {
            if sys::avcodec_send_frame(&mut *self.context, &*self.frame) < 0
                || sys::avcodec_receive_packet(&mut *self.context, packet.as_ptr()) < 0
            {
                return None;
            }
        }
        self.frame.pts += i64::from(self.frame.nb_samples);
        let data = packet.get_data();
        output.get_mut(..data.len())?.copy_from_slice(data);
        (!data.is_empty()).then_some(data.len())
    }
}
