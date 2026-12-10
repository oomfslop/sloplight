#[cfg(target_os = "macos")]
mod coreaudio;
mod sdl;

use std::ffi::{c_char, c_int, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use moonlight_common::*;
use opusic_sys::*;
use sdl3_sys::everything::*;

use crate::session::get_sdl_error;

pub static MUTED: AtomicBool = AtomicBool::new(false);

struct Playback {
    config: OpusMultistreamConfiguration,
    output: Option<Output>,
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
    Renderer::create(&config).is_some()
}

enum Renderer {
    Sdl(sdl::SdlRenderer),
    #[cfg(target_os = "macos")]
    CoreAudio(coreaudio::CoreAudioRenderer),
}

impl Renderer {
    fn create(config: &OpusMultistreamConfiguration) -> Option<Renderer> {
        // An explicit ML_AUDIO fails if the requested backend fails
        let ml_audio = std::env::var("ML_AUDIO").unwrap_or_default();
        match ml_audio.to_lowercase().as_str() {
            "" => {}
            "sdl" => return sdl::SdlRenderer::new(config).map(Renderer::Sdl),
            #[cfg(target_os = "macos")]
            "coreaudio" => return coreaudio::CoreAudioRenderer::new(config).map(Renderer::CoreAudio),
            _ => {
                error!("Unknown audio backend: {ml_audio}");
                return None;
            }
        }

        // SDL's CoreAudio backend keeps 30-45 ms queued in its AudioQueue
        #[cfg(target_os = "macos")]
        if let Some(renderer) = coreaudio::CoreAudioRenderer::new(config) {
            return Some(Renderer::CoreAudio(renderer));
        }

        sdl::SdlRenderer::new(config).map(Renderer::Sdl)
    }

    fn get_buffer(&mut self) -> &mut [f32] {
        match self {
            Renderer::Sdl(renderer) => renderer.get_buffer(),
            #[cfg(target_os = "macos")]
            Renderer::CoreAudio(renderer) => renderer.get_buffer(),
        }
    }

    // Returns false if the renderer failed and must be recreated
    fn submit(&mut self, frames: usize) -> bool {
        match self {
            Renderer::Sdl(renderer) => renderer.submit(frames),
            #[cfg(target_os = "macos")]
            Renderer::CoreAudio(renderer) => renderer.submit(frames),
        }
    }
}

struct Output {
    renderer: Renderer,
    decoder: *mut OpusMSDecoder,
    channels: usize,
}

// SAFETY: the Opus decoder and the renderer are only used under the PLAYBACK lock
unsafe impl Send for Output {}

impl Output {
    fn new(config: &OpusMultistreamConfiguration) -> Option<Output> {
        let renderer = Renderer::create(config)?;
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
        Some(Output { renderer, decoder, channels: config.channel_count as usize })
    }

    fn play(&mut self, sample: &[u8]) -> bool {
        let buffer = self.renderer.get_buffer();
        let decoded = unsafe {
            opus_multistream_decode_float(
                self.decoder,
                sample.as_ptr(),
                sample.len() as i32,
                buffer.as_mut_ptr(),
                (buffer.len() / self.channels) as c_int,
                0,
            )
        };
        self.renderer.submit(decoded.max(0) as usize)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        unsafe { opus_multistream_decoder_destroy(self.decoder) };
    }
}

unsafe extern "C" fn init(_: c_int, config: *mut OpusMultistreamConfiguration, _: *mut c_void, _: c_int) -> c_int {
    let config = unsafe { *config };
    *PLAYBACK.lock().unwrap() = Some(Playback { config, output: Output::new(&config), sample_count: 0, drop_until: None });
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
    if let Some(output) = playback.output.as_mut() {
        // No data asks Opus to conceal a lost packet
        let sample = if data.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length as usize) } };
        if !output.play(sample) {
            warn!("Reinitializing audio renderer after failure");
            playback.output = None;
        }
    }
    // Only try to recreate the audio renderer every 200 samples (1 second)
    // to avoid thrashing if the audio device is unavailable.
    if playback.output.is_none() && playback.sample_count % 200 == 0 {
        // Initialization blocks playback, so drop as many samples as it took
        // to get back to real time
        let start = Instant::now();
        playback.output = Output::new(&playback.config);
        if playback.output.is_some() {
            let took = start.elapsed();
            playback.drop_until = Some(Instant::now() + took);
            info!("Audio reinitialization took {} ms - starting drop window", took.as_millis());
        }
    }
}
