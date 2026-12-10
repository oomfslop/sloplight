use std::ffi::{CStr, CString, c_int};
use std::ptr::null_mut;
use std::time::Duration;

use moonlight_common::*;
use sdl3_sys::everything::*;

use crate::session::get_sdl_error;

pub struct SdlRenderer {
    stream: *mut SDL_AudioStream,
    buffer: Vec<f32>,
    channels: usize,
    frame_duration_ms: usize,
}

impl SdlRenderer {
    pub fn new(config: &OpusMultistreamConfiguration) -> Option<SdlRenderer> {
        if !unsafe { SDL_InitSubSystem(SDL_INIT_AUDIO) } {
            error!("SDL_InitSubSystem(SDL_INIT_AUDIO) failed: {}", get_sdl_error());
            return None;
        }

        // On PulseAudio systems, setting a value too small can cause underruns for other
        // applications sharing this output device. We impose a floor of 480 samples (10 ms)
        // to mitigate this issue. Otherwise, we will buffer up to 3 frames of audio which
        // is 15 ms at regular 5 ms frames and 30 ms at 10 ms frames for slow connections.
        // The buffering helps avoid audio underruns due to network jitter.
        let samples = 480.max(config.samples_per_frame * 3);
        let samples_hint = CString::new(samples.to_string()).unwrap();
        unsafe { SDL_SetHint(SDL_HINT_AUDIO_DEVICE_SAMPLE_FRAMES, samples_hint.as_ptr()) };

        let mut spec = SDL_AudioSpec { format: SDL_AUDIO_F32, channels: config.channel_count, freq: config.sample_rate };
        let stream = unsafe { SDL_OpenAudioDeviceStream(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec, None, null_mut()) };
        if stream.is_null() {
            error!("Failed to open audio device: {}", get_sdl_error());
            unsafe { SDL_QuitSubSystem(SDL_INIT_AUDIO) };
            return None;
        }

        let channels = config.channel_count as usize;
        let frame_bytes = channels * size_of::<f32>();
        let mut obtained: c_int = 0;
        unsafe { SDL_GetAudioDeviceFormat(SDL_GetAudioStreamDevice(stream), &mut spec, &mut obtained) };
        info!("Desired audio buffer: {samples} samples ({} bytes)", samples as usize * frame_bytes);
        info!("Obtained audio buffer: {obtained} samples ({} bytes)", obtained as usize * frame_bytes);
        info!("SDL audio driver: {}", unsafe { CStr::from_ptr(SDL_GetCurrentAudioDriver()) }.to_string_lossy());

        unsafe { SDL_ResumeAudioStreamDevice(stream) };
        let samples_per_frame = config.samples_per_frame as usize;
        Some(SdlRenderer {
            stream,
            buffer: vec![0.0; samples_per_frame * channels],
            channels,
            frame_duration_ms: samples_per_frame / (config.sample_rate as usize / 1000),
        })
    }

    pub fn get_buffer(&mut self) -> &mut [f32] {
        &mut self.buffer
    }

    pub fn submit(&mut self, frames: usize) -> bool {
        if frames == 0 {
            return true;
        }
        // Don't queue if there's already more than 30 ms of audio data waiting
        // in Moonlight's audio queue.
        if LiGetPendingAudioDuration() > 30 {
            return true;
        }
        // Provide backpressure on the queue to ensure too many frames don't build up
        // in SDL's audio queue, but don't wait forever to avoid a deadlock if the
        // audio device fails.
        let frame_size = self.buffer.len() * size_of::<f32>();
        for _ in 0..100 {
            let queued = unsafe { SDL_GetAudioStreamQueued(self.stream) }.max(0) as usize;
            if queued / frame_size * self.frame_duration_ms <= 50 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let len = frames * self.channels * size_of::<f32>();
        if !unsafe { SDL_PutAudioStreamData(self.stream, self.buffer.as_ptr().cast(), len as c_int) } {
            error!("Failed to queue audio sample: {}", get_sdl_error());
            return false;
        }
        true
    }
}

impl Drop for SdlRenderer {
    fn drop(&mut self) {
        unsafe {
            SDL_DestroyAudioStream(self.stream);
            SDL_QuitSubSystem(SDL_INIT_AUDIO);
        }
    }
}
