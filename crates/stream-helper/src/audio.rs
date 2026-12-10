use std::ffi::{c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use moonlight_common::*;
use opusic_sys::*;
use sdl3_sys::everything::*;

use crate::session::get_sdl_error;

pub static MUTED: AtomicBool = AtomicBool::new(false);

struct Playback {
    config: OpusMultistreamConfiguration,
    renderer: Option<Renderer>,
    sample_count: u32,
    drop_until: Option<Instant>,
}

static PLAYBACK: Mutex<Option<Playback>> = Mutex::new(None);

pub fn create_callbacks() -> AudioRendererCallbacks {
    let mut callbacks = unsafe { std::mem::zeroed::<AudioRendererCallbacks>() };
    unsafe { LiInitializeAudioCallbacks(&mut callbacks) };
    callbacks.init = Some(init);
    callbacks.cleanup = Some(cleanup);
    callbacks.decode_and_play_sample = Some(decode_and_play_sample);
    callbacks.capabilities = CAPABILITY_SUPPORTS_ARBITRARY_AUDIO_DURATION;
    callbacks
}

pub fn test_audio(audio_configuration: c_int) -> bool {
    let config = OpusMultistreamConfiguration {
        sample_rate: 48000,
        channel_count: get_channel_count_from_audio_configuration(audio_configuration),
        streams: 0,
        coupled_streams: 0,
        samples_per_frame: 240,
        mapping: [0; AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT],
    };
    AudioDevice::open(&config).is_some()
}

struct AudioDevice {
    stream: *mut SDL_AudioStream,
}

impl AudioDevice {
    fn open(config: &OpusMultistreamConfiguration) -> Option<AudioDevice> {
        if !unsafe { SDL_InitSubSystem(SDL_INIT_AUDIO) } {
            error!("SDL_InitSubSystem(SDL_INIT_AUDIO) failed: {}", get_sdl_error());
            return None;
        }
        let spec = SDL_AudioSpec { format: SDL_AUDIO_F32, channels: config.channel_count, freq: config.sample_rate };
        let stream = unsafe { SDL_OpenAudioDeviceStream(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec, None, null_mut()) };
        if stream.is_null() {
            error!("Failed to open audio device: {}", get_sdl_error());
            unsafe { SDL_QuitSubSystem(SDL_INIT_AUDIO) };
            return None;
        }
        Some(AudioDevice { stream })
    }
}

impl Drop for AudioDevice {
    fn drop(&mut self) {
        unsafe {
            SDL_DestroyAudioStream(self.stream);
            SDL_QuitSubSystem(SDL_INIT_AUDIO);
        }
    }
}

struct Renderer {
    device: AudioDevice,
    decoder: *mut OpusMSDecoder,
    channels: usize,
    samples_per_frame: usize,
    frame_duration_ms: usize,
    buffer: Vec<f32>,
}

// SAFETY: the Opus decoder and the SDL stream are only used under the PLAYBACK lock
unsafe impl Send for Renderer {}

impl Renderer {
    fn new(config: &OpusMultistreamConfiguration) -> Option<Renderer> {
        let device = AudioDevice::open(config)?;
        info!("SDL audio driver: {}", unsafe { std::ffi::CStr::from_ptr(SDL_GetCurrentAudioDriver()) }.to_string_lossy());
        unsafe { SDL_ResumeAudioStreamDevice(device.stream) };
        let mut error = 0;
        let decoder = unsafe {
            opus_multistream_decoder_create(
                config.sample_rate,
                config.channel_count,
                config.streams,
                config.coupled_streams,
                config.mapping.as_ptr(),
                &mut error,
            )
        };
        if decoder.is_null() {
            error!("Failed to create decoder: {error}");
            return None;
        }
        info!("Audio stream has {} channels", config.channel_count);
        let (channels, samples_per_frame) = (config.channel_count as usize, config.samples_per_frame as usize);
        Some(Renderer {
            device,
            decoder,
            channels,
            samples_per_frame,
            frame_duration_ms: samples_per_frame / (config.sample_rate as usize / 1000),
            buffer: vec![0.0; channels * samples_per_frame],
        })
    }

    fn play(&mut self, sample: &[u8]) -> bool {
        let decoded = unsafe {
            opus_multistream_decode_float(
                self.decoder,
                sample.as_ptr(),
                sample.len() as i32,
                self.buffer.as_mut_ptr(),
                self.samples_per_frame as c_int,
                0,
            )
        };
        if decoded <= 0 {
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
        let frame_size = self.samples_per_frame * self.channels * size_of::<f32>();
        for _ in 0..100 {
            let queued = unsafe { SDL_GetAudioStreamQueued(self.device.stream) }.max(0) as usize;
            if queued / frame_size * self.frame_duration_ms <= 50 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let len = decoded as usize * self.channels * size_of::<f32>();
        if !unsafe { SDL_PutAudioStreamData(self.device.stream, self.buffer.as_ptr().cast(), len as c_int) } {
            error!("Failed to queue audio sample: {}", get_sdl_error());
            return false;
        }
        true
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe { opus_multistream_decoder_destroy(self.decoder) };
    }
}

unsafe extern "C" fn init(_: c_int, config: *mut OpusMultistreamConfiguration, _: *mut c_void, _: c_int) -> c_int {
    let config = unsafe { *config };
    *PLAYBACK.lock().unwrap() = Some(Playback { config, renderer: Renderer::new(&config), sample_count: 0, drop_until: None });
    0
}

unsafe extern "C" fn cleanup() {
    PLAYBACK.lock().unwrap().take();
}

unsafe extern "C" fn decode_and_play_sample(data: *mut c_char, length: c_int) {
    let mut playback = PLAYBACK.lock().unwrap();
    let Some(playback) = playback.as_mut() else { return };
    if playback.sample_count == 0 && !unsafe { SDL_SetCurrentThreadPriority(SDL_THREAD_PRIORITY_HIGH) } {
        warn!("Unable to set audio thread to high priority: {}", get_sdl_error());
    }
    if let Some(until) = playback.drop_until {
        if Instant::now() < until {
            return;
        }
        playback.drop_until = None;
        info!("Audio drop window has ended");
    }
    playback.sample_count += 1;
    if MUTED.load(Ordering::Relaxed) {
        return;
    }
    if let Some(renderer) = playback.renderer.as_mut() {
        let sample = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length as usize) };
        if !renderer.play(sample) {
            warn!("Reinitializing audio renderer after failure");
            playback.renderer = None;
        }
    }
    // Only try to recreate the audio renderer every 200 samples (1 second)
    // to avoid thrashing if the audio device is unavailable.
    if playback.renderer.is_none() && playback.sample_count % 200 == 0 {
        // Initialization blocks playback, so drop as many samples as it took
        // to get back to real time
        let start = Instant::now();
        playback.renderer = Renderer::new(&playback.config);
        if playback.renderer.is_some() {
            let took = start.elapsed();
            playback.drop_until = Some(Instant::now() + took);
            info!("Audio reinitialization took {} ms - starting drop window", took.as_millis());
        }
    }
}
