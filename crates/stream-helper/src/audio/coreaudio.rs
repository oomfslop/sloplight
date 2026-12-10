use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use moonlight_common::*;
use objc2_audio_toolbox::*;
use objc2_core_audio::*;
use objc2_core_audio_types::*;

const JITTER_BUCKET_US: u64 = 5_000_000;
const STREAM_GAP_US: u64 = 1_000_000;
const MAX_TARGET_MS: u32 = 150;
const WARMUP_US: u64 = 2_000_000;

#[derive(Clone, Copy, Default)]
struct JitterBucket {
    min_delay_us: i64,
    max_lateness_us: i64,
}

struct Consumer {
    rebuffering: bool,
    fade_in_frames: u32,
    last_output: Vec<f32>,
}

// Single producer (submit) and single consumer (render_callback), counted in frames
struct Shared {
    channels: usize,
    sample_rate: u32,
    ring: Box<[UnsafeCell<f32>]>,
    ring_frames: u64,
    write_frame: AtomicU64,
    read_frame: AtomicU64,
    // How much the consumer buffers before playing again after running dry
    target_frames: AtomicU32,
    underruns: AtomicU32,
    consumer: UnsafeCell<Consumer>,
}

pub struct CoreAudioRenderer {
    output_unit: AudioUnit,
    varispeed: AudioUnit,
    shared: Box<Shared>,
    samples_per_frame: u32,
    decode_buffer: Vec<f32>,

    skipped_frame: Vec<f32>,
    has_skipped_frame: bool,
    drops: u32,
    handled_underruns: u32,
    underrun_pad_frames: u32,
    last_pad_change_us: u64,
    window_start_us: u64,
    window_min_buffered: u64,
    playback_rate: f32,

    jitter_buckets: [JitterBucket; 6],
    jitter_bucket: usize,
    jitter_bucket_start_us: u64,
    timeline_start_us: u64,
    timeline_frames: u64,
    first_arrival_us: u64,
    last_arrival_us: u64,
    jitter_frames: u32,
    logged_target_frames: u32,
}

// SAFETY: the units and the producer side are only used under the PLAYBACK lock
unsafe impl Send for CoreAudioRenderer {}

fn get_device_property<T: Default>(device: AudioObjectID, selector: u32, scope: u32) -> T {
    let address = AudioObjectPropertyAddress { mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain };
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    value
}

fn set_unit_property<T>(unit: AudioUnit, id: u32, scope: u32, value: &T) -> i32 {
    unsafe { AudioUnitSetProperty(unit, id, scope, 0, (value as *const T).cast(), size_of::<T>() as u32) }
}

fn get_unit_property<T: Default>(unit: AudioUnit, id: u32, scope: u32) -> T {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    unsafe { AudioUnitGetProperty(unit, id, scope, 0, NonNull::from(&mut value).cast(), NonNull::from(&mut size)) };
    value
}

fn create_unit(unit_type: u32, sub_type: u32) -> AudioUnit {
    let mut desc = AudioComponentDescription {
        componentType: unit_type,
        componentSubType: sub_type,
        componentManufacturer: kAudioUnitManufacturer_Apple,
        componentFlags: 0,
        componentFlagsMask: 0,
    };
    let component = unsafe { AudioComponentFindNext(null_mut(), NonNull::from(&mut desc)) };
    let mut unit = null_mut();
    if component.is_null() || unsafe { AudioComponentInstanceNew(component, NonNull::from(&mut unit)) } != 0 {
        return null_mut();
    }
    unit
}

impl CoreAudioRenderer {
    pub fn new(config: &OpusMultistreamConfiguration) -> Option<CoreAudioRenderer> {
        let channels = config.channel_count as usize;
        let sample_rate = config.sample_rate as u32;
        let samples_per_frame = config.samples_per_frame as u32;
        let ring_frames = sample_rate as u64 / 2;
        let decode_buffer = vec![0.0; samples_per_frame as usize * channels];
        let renderer = CoreAudioRenderer {
            output_unit: create_unit(kAudioUnitType_Output, kAudioUnitSubType_DefaultOutput),
            varispeed: create_unit(kAudioUnitType_FormatConverter, kAudioUnitSubType_Varispeed),
            shared: Box::new(Shared {
                channels,
                sample_rate,
                ring: (0..ring_frames as usize * channels).map(|_| UnsafeCell::new(0.0)).collect(),
                ring_frames,
                write_frame: AtomicU64::new(0),
                read_frame: AtomicU64::new(0),
                target_frames: AtomicU32::new(samples_per_frame / 2),
                underruns: AtomicU32::new(0),
                consumer: UnsafeCell::new(Consumer { rebuffering: true, fade_in_frames: 0, last_output: vec![0.0; channels] }),
            }),
            samples_per_frame,
            skipped_frame: Vec::with_capacity(decode_buffer.len()),
            decode_buffer,
            has_skipped_frame: false,
            drops: 0,
            handled_underruns: 0,
            underrun_pad_frames: 0,
            last_pad_change_us: 0,
            window_start_us: 0,
            window_min_buffered: u64::MAX,
            playback_rate: 1.0,
            jitter_buckets: Default::default(),
            jitter_bucket: 0,
            jitter_bucket_start_us: 0,
            timeline_start_us: 0,
            timeline_frames: 0,
            first_arrival_us: 0,
            last_arrival_us: 0,
            jitter_frames: 0,
            logged_target_frames: 0,
        };
        let (output_unit, varispeed) = (renderer.output_unit, renderer.varispeed);
        if output_unit.is_null() || varispeed.is_null() {
            error!("Failed to create CoreAudio units");
            return None;
        }

        let format = AudioStreamBasicDescription {
            mSampleRate: sample_rate as f64,
            mFormatID: kAudioFormatLinearPCM,
            // Varispeed only takes non-interleaved float
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
            mBytesPerPacket: size_of::<f32>() as u32,
            mFramesPerPacket: 1,
            mBytesPerFrame: size_of::<f32>() as u32,
            mChannelsPerFrame: channels as u32,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let err = [
            (varispeed, kAudioUnitScope_Input),
            (varispeed, kAudioUnitScope_Output),
            (output_unit, kAudioUnitScope_Input),
        ]
        .into_iter()
        .map(|(unit, scope)| set_unit_property(unit, kAudioUnitProperty_StreamFormat, scope, &format))
        .find(|&err| err != 0);
        if let Some(err) = err {
            error!("Failed to set CoreAudio stream format: {err}");
            return None;
        }

        if channels > 2 {
            // Opus channel order after remapping: FL FR FC LFE BL BR SL SR
            let labels = [
                kAudioChannelLabel_Left,
                kAudioChannelLabel_Right,
                kAudioChannelLabel_Center,
                kAudioChannelLabel_LFEScreen,
                kAudioChannelLabel_LeftSurround,
                kAudioChannelLabel_RightSurround,
                kAudioChannelLabel_LeftSurroundDirect,
                kAudioChannelLabel_RightSurroundDirect,
            ];
            let size = std::mem::offset_of!(AudioChannelLayout, mChannelDescriptions)
                + channels * size_of::<AudioChannelDescription>();
            let mut layout_data = vec![0u32; size.div_ceil(size_of::<u32>())];
            let layout = layout_data.as_mut_ptr().cast::<AudioChannelLayout>();
            unsafe {
                (*layout).mChannelLayoutTag = kAudioChannelLayoutTag_UseChannelDescriptions;
                (*layout).mNumberChannelDescriptions = channels as u32;
                let descriptions = (&raw mut (*layout).mChannelDescriptions).cast::<AudioChannelDescription>();
                for i in 0..channels {
                    (*descriptions.add(i)).mChannelLabel = labels.get(i).copied().unwrap_or(kAudioChannelLabel_Unused);
                }
                AudioUnitSetProperty(
                    output_unit,
                    kAudioUnitProperty_AudioChannelLayout,
                    kAudioUnitScope_Input,
                    0,
                    layout.cast(),
                    size as u32,
                );
            }
        }

        let device: AudioObjectID =
            get_unit_property(output_unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global);
        let transport: u32 = get_device_property(device, kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal);

        // Shrinking the buffer on AirPods makes other apps' running audio glitch when
        // Game Mode retunes the link, and saves little next to their 30+ ms of latency
        if transport != kAudioDeviceTransportTypeBluetooth && transport != kAudioDeviceTransportTypeBluetoothLE {
            // Half an Opus frame per device cycle; the device clamps this to its own range
            set_unit_property(output_unit, kAudioDevicePropertyBufferFrameSize, kAudioUnitScope_Global, &(samples_per_frame / 2));
        }

        let callback = AURenderCallbackStruct {
            inputProc: Some(render_callback),
            inputProcRefCon: (&*renderer.shared as *const Shared).cast_mut().cast(),
        };
        let err = set_unit_property(varispeed, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, &callback);
        if err != 0 {
            error!("Failed to set CoreAudio render callback: {err}");
            return None;
        }

        let connection = AudioUnitConnection { sourceAudioUnit: varispeed, sourceOutputNumber: 0, destInputNumber: 0 };
        let err = set_unit_property(output_unit, kAudioUnitProperty_MakeConnection, kAudioUnitScope_Input, &connection);
        if err != 0 {
            error!("Failed to connect CoreAudio units: {err}");
            return None;
        }

        let mut err = unsafe { AudioUnitInitialize(varispeed) };
        if err == 0 {
            err = unsafe { AudioUnitInitialize(output_unit) };
        }
        if err != 0 {
            error!("AudioUnitInitialize() failed: {err}");
            return None;
        }

        let device_rate: f64 = get_device_property(device, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal);
        let buffer_frames: u32 = get_device_property(device, kAudioDevicePropertyBufferFrameSize, kAudioObjectPropertyScopeOutput);
        let latency_frames: u32 = get_device_property(device, kAudioDevicePropertyLatency, kAudioObjectPropertyScopeOutput);
        let varispeed_latency: f64 = get_unit_property(varispeed, kAudioUnitProperty_Latency, kAudioUnitScope_Global);
        info!(
            "CoreAudio output: {device_rate:.0} Hz, buffer {buffer_frames} frames, latency {latency_frames} frames, varispeed latency {:.2} ms",
            varispeed_latency * 1000.0
        );

        let err = unsafe { AudioOutputUnitStart(output_unit) };
        if err != 0 {
            error!("AudioOutputUnitStart() failed: {err}");
            return None;
        }

        Some(renderer)
    }

    pub fn get_buffer(&mut self) -> &mut [f32] {
        &mut self.decode_buffer
    }

    fn track_arrival(&mut self, now_us: u64, frames: u32) {
        // A pause longer than any stall we'd buffer for is a gap in the stream
        // (host stopped sending, packets flushed), not lateness
        if self.first_arrival_us == 0 {
            self.first_arrival_us = now_us;
        }
        // The host's backlog arrives in a burst at the start, ahead of the
        // schedule everything after it follows
        if now_us - self.first_arrival_us < WARMUP_US {
            return;
        }

        if self.last_arrival_us == 0 || now_us - self.last_arrival_us > STREAM_GAP_US {
            self.timeline_start_us = now_us;
            self.timeline_frames = 0;
            self.jitter_buckets.fill(JitterBucket { min_delay_us: i64::MAX, max_lateness_us: 0 });
            self.jitter_bucket_start_us = now_us;
        }
        self.last_arrival_us = now_us;

        let bucket_count = self.jitter_buckets.len();
        if now_us - self.jitter_bucket_start_us >= JITTER_BUCKET_US {
            self.jitter_bucket = (self.jitter_bucket + 1) % bucket_count;
            self.jitter_buckets[self.jitter_bucket] = JitterBucket { min_delay_us: i64::MAX, max_lateness_us: 0 };
            self.jitter_bucket_start_us = now_us;
        }

        let sample_rate = self.shared.sample_rate as u64;
        let delay_us = (now_us - self.timeline_start_us) as i64 - (self.timeline_frames * 1_000_000 / sample_rate) as i64;
        self.timeline_frames += frames as u64;

        // The earliest arrival of the last two buckets is "on time"; looking back
        // only that far follows the drift between the host's clock and ours
        let previous = self.jitter_buckets[(self.jitter_bucket + bucket_count - 1) % bucket_count];
        let current = &mut self.jitter_buckets[self.jitter_bucket];
        current.min_delay_us = current.min_delay_us.min(delay_us);
        current.max_lateness_us = current.max_lateness_us.max(delay_us - current.min_delay_us.min(previous.min_delay_us));

        let peak_us = self.jitter_buckets.iter().map(|bucket| bucket.max_lateness_us).fold(0, i64::max);
        self.jitter_frames = (peak_us * sample_rate as i64 / 1_000_000) as u32;
    }

    fn adjust_buffering(&mut self, now_us: u64, buffered: u64) {
        let spf = self.samples_per_frame;
        let sample_rate = self.shared.sample_rate;
        let underruns = self.shared.underruns.load(Ordering::Relaxed);
        if underruns != self.handled_underruns {
            self.handled_underruns = underruns;
            self.underrun_pad_frames = (self.underrun_pad_frames + spf).min(4 * spf);
            self.last_pad_change_us = now_us;
        } else if self.underrun_pad_frames > 0 && now_us - self.last_pad_change_us > 30_000_000 {
            self.underrun_pad_frames -= self.underrun_pad_frames.min(spf / 2);
            self.last_pad_change_us = now_us;
        }

        let desired = (self.jitter_frames + spf / 2 + self.underrun_pad_frames).min(sample_rate * MAX_TARGET_MS / 1000);
        let mut target = self.shared.target_frames.load(Ordering::Relaxed);
        let window_ended = now_us - self.window_start_us >= 500_000;
        if desired > target {
            // Grow at once, so the burst that follows a stall is kept
            target = desired;
        } else if window_ended && desired < target {
            target = desired.max(target - target.min(spf / 2));
        }
        self.shared.target_frames.store(target, Ordering::Relaxed);

        if target > self.logged_target_frames + spf || target + spf < self.logged_target_frames {
            self.logged_target_frames = target;
            let to_ms = |frames: u32| frames as f64 * 1000.0 / sample_rate as f64;
            info!(
                "CoreAudio: buffer target {:.1} ms (jitter {:.1} ms, underrun pad {:.1} ms)",
                to_ms(target),
                to_ms(self.jitter_frames),
                to_ms(self.underrun_pad_frames)
            );
        }

        self.window_min_buffered = self.window_min_buffered.min(buffered);
        if !window_ended {
            return;
        }

        // The host's clock never quite matches the output device's: play slightly
        // faster or slower to keep the buffer near its target instead of dropping
        // or running dry. 0.2% is a few cents of pitch, which nobody hears.
        let rate = if self.window_min_buffered > (target + spf) as u64 {
            1.002
        } else if self.window_min_buffered + ((spf / 4) as u64) < target as u64 {
            0.998
        } else {
            1.0
        };
        if rate != self.playback_rate {
            self.playback_rate = rate;
            unsafe { AudioUnitSetParameter(self.varispeed, kVarispeedParam_PlaybackRate, kAudioUnitScope_Global, 0, rate, 0) };
        }

        self.window_start_us = now_us;
        self.window_min_buffered = u64::MAX;
    }

    pub fn submit(&mut self, frames: usize) -> bool {
        if frames == 0 {
            return true;
        }
        let channels = self.shared.channels;

        let now_us = LiGetMicroseconds();
        let write = self.shared.write_frame.load(Ordering::Relaxed);
        let buffered = write - self.shared.read_frame.load(Ordering::Acquire);
        self.track_arrival(now_us, frames as u32);
        self.adjust_buffering(now_us, buffered);

        // Only a burst after a stall, or the device's clock swinging (AirPods do when
        // a window goes fullscreen), gets this far ahead; the rate adjustment would
        // take too long to catch up
        if buffered + frames as u64 > self.shared.ring_frames
            || buffered > (self.shared.target_frames.load(Ordering::Relaxed) + 4 * self.samples_per_frame) as u64
        {
            self.drops += 1;
            if !self.has_skipped_frame {
                self.skipped_frame.clear();
                self.skipped_frame.extend_from_slice(&self.decode_buffer[..frames * channels]);
                self.has_skipped_frame = true;
            }
            return true;
        }

        // The first skipped frame continues what was written before it, so fading it
        // out into this one splices the two without a click
        let fade_frames = if self.has_skipped_frame { frames.min(self.skipped_frame.len() / channels) } else { 0 };
        self.has_skipped_frame = false;
        for i in 0..frames {
            let dst = ((write + i as u64) % self.shared.ring_frames) as usize * channels;
            for c in 0..channels {
                let mut sample = self.decode_buffer[i * channels + c];
                if i < fade_frames {
                    let mix = i as f32 / fade_frames as f32;
                    sample = sample * mix + self.skipped_frame[i * channels + c] * (1.0 - mix);
                }
                // SAFETY: frames past the write cursor are not read until it is published below
                unsafe { *self.shared.ring[dst + c].get() = sample };
            }
        }
        self.shared.write_frame.store(write + frames as u64, Ordering::Release);
        true
    }
}

impl Drop for CoreAudioRenderer {
    fn drop(&mut self) {
        unsafe {
            if !self.output_unit.is_null() {
                AudioOutputUnitStop(self.output_unit);
                AudioUnitUninitialize(self.output_unit);
                AudioComponentInstanceDispose(self.output_unit);
            }
            if !self.varispeed.is_null() {
                AudioUnitUninitialize(self.varispeed);
                AudioComponentInstanceDispose(self.varispeed);
            }
        }
        if self.shared.write_frame.load(Ordering::Relaxed) > 0 {
            info!(
                "CoreAudio: {} underruns, {} dropped frames, final buffer target {:.1} ms",
                self.shared.underruns.load(Ordering::Relaxed),
                self.drops,
                self.shared.target_frames.load(Ordering::Relaxed) as f64 * 1000.0 / self.shared.sample_rate as f64
            );
        }
    }
}

unsafe extern "C-unwind" fn render_callback(
    context: NonNull<c_void>,
    _: NonNull<AudioUnitRenderActionFlags>,
    _: NonNull<AudioTimeStamp>,
    _: u32,
    frame_count: u32,
    data: *mut AudioBufferList,
) -> i32 {
    let shared = unsafe { context.cast::<Shared>().as_ref() };
    // SAFETY: only this callback touches the consumer state, and CoreAudio never runs it concurrently
    let consumer = unsafe { &mut *shared.consumer.get() };
    let channels = shared.channels;
    let buffers = unsafe { (&raw mut (*data).mBuffers).cast::<AudioBuffer>() };
    let output = |c: usize| unsafe { (*buffers.add(c)).mData.cast::<f32>() };
    let frame_count = frame_count as u64;

    let read = shared.read_frame.load(Ordering::Relaxed);
    let available = shared.write_frame.load(Ordering::Acquire) - read;
    if consumer.rebuffering && available >= shared.target_frames.load(Ordering::Relaxed) as u64 + frame_count {
        consumer.rebuffering = false;
        consumer.fade_in_frames = shared.sample_rate / 1000;
    }

    let frames = if consumer.rebuffering { 0 } else { frame_count.min(available) };
    let fade_length = (shared.sample_rate / 1000) as f32;
    for i in 0..frames {
        let src = ((read + i) % shared.ring_frames) as usize * channels;
        let mut gain = 1.0;
        if consumer.fade_in_frames > 0 {
            gain = 1.0 - consumer.fade_in_frames as f32 / fade_length;
            consumer.fade_in_frames -= 1;
        }
        for c in 0..channels {
            unsafe { *output(c).add(i as usize) = *shared.ring[src + c].get() * gain };
        }
    }
    shared.read_frame.store(read + frames, Ordering::Release);
    if frames > 0 {
        for c in 0..channels {
            consumer.last_output[c] = unsafe { *output(c).add(frames as usize - 1) };
        }
    }

    if frames < frame_count {
        if !consumer.rebuffering {
            consumer.rebuffering = true;
            shared.underruns.fetch_add(1, Ordering::Relaxed);
        }
        // Decay from the last sample instead of cutting to silence, which clicks
        for i in frames..frame_count {
            for c in 0..channels {
                consumer.last_output[c] *= 0.9;
                unsafe { *output(c).add(i as usize) = consumer.last_output[c] };
            }
        }
    }
    0
}
