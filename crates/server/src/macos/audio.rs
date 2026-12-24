//! Host audio: a CoreAudio tap of the whole system, or an input device through AVFoundation

use std::any::Any;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use std::{mem, slice};

use dispatch2::{
    DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained, DispatchSemaphore,
    DispatchTime,
};
use log::{debug, error, info, warn};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
};
use objc2_av_foundation::{
    AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate, AVCaptureConnection,
    AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceTypeExternal, AVCaptureDeviceTypeMicrophone,
    AVCaptureOutput, AVCaptureSession, AVMediaTypeAudio,
};
use objc2_avf_audio::{
    AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsFloatKey, AVLinearPCMIsNonInterleaved,
    AVNumberOfChannelsKey, AVSampleRateKey,
};
use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
    AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap,
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress, AudioObjectSetPropertyData, CATapDescription, CATapMuteBehavior,
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioDevicePropertyBufferFrameSize,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyScopeInput,
    kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectUnknown, kAudioSubTapDriftCompensationKey,
    kAudioSubTapUIDKey,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    AudioTimeStamp, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFDictionary, CFRetained};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString, NSUUID};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::to_str;

/// Real-time safe
struct SampleSink {
    samples: Producer<f32>,
    arrived: DispatchRetained<DispatchSemaphore>,
}

impl SampleSink {
    /// Drops the samples if they don't all fit
    fn push(&mut self, samples: &[f32]) {
        if let Ok(chunk) = self.samples.write_chunk_uninit(samples.len()) {
            chunk.fill_from_iter(samples.iter().copied());
        }
        self.arrived.signal();
    }
}

pub struct AudioCapture {
    _source: Box<dyn Any>,
    samples: Consumer<f32>,
    arrived: DispatchRetained<DispatchSemaphore>,
}

impl AudioCapture {
    fn open(
        sink: &str,
        channels: u32,
        sample_rate: u32,
        frame_size: u32,
        plays_on_host: bool,
    ) -> Option<AudioCapture> {
        // 30ms of audio (6 packets of 240 32-bit samples per channel), in whole pages
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let bytes = (6 * 240 * channels as usize * size_of::<f32>()).next_multiple_of(page);
        let (producer, samples) = RingBuffer::new(bytes / size_of::<f32>());
        let arrived = DispatchSemaphore::new(0);
        let output = SampleSink {
            samples: producer,
            arrived: arrived.clone(),
        };
        let source: Box<dyn Any> = if sink.is_empty() {
            info!("Using macOS system audio tap for capture.");
            info!("Sample rate: {sample_rate}, Frame size: {frame_size}, Channels: {channels}");
            let Some(tap) =
                SystemTap::start(sample_rate, frame_size, channels, plays_on_host, output)
            else {
                error!("Failed to setup system audio tap.");
                return None;
            };
            Box::new(tap)
        } else {
            info!("Using configured audio sink {sink} for capture.");
            let devices = find_microphones();
            let Some(device) = devices
                .iter()
                .find(|device| unsafe { device.localizedName() }.to_string() == sink)
            else {
                error!(
                    "opening microphone '{sink}' failed. Please set a valid input source in the Sunshine config."
                );
                error!("Available inputs:");
                for device in &devices {
                    error!("\t{}", unsafe { device.localizedName() });
                }
                return None;
            };
            let Some(microphone) = Microphone::start(&device, sample_rate, channels, output) else {
                error!("Failed to setup microphone.");
                return None;
            };
            Box::new(microphone)
        };
        Some(AudioCapture {
            _source: source,
            samples,
            arrived,
        })
    }

    /// Fills the output, with silence and false after 5 seconds without audio
    fn read(&mut self, output: &mut [f32]) -> bool {
        let mut filled = 0;
        while filled < output.len() {
            let count = self.samples.slots().min(output.len() - filled);
            if count == 0 {
                let timeout = DispatchTime::try_from(Duration::from_secs(5)).unwrap();
                if self.arrived.wait(timeout) != 0 {
                    warn!("Audio sample timeout - no audio data received within 5 seconds");
                    output.fill(0.0);
                    return false;
                }
                continue;
            }
            if let Ok(chunk) = self.samples.read_chunk(count) {
                for (output, sample) in output[filled..].iter_mut().zip(chunk) {
                    *output = sample;
                }
            }
            filled += count;
        }
        true
    }
}

fn describe_status(status: i32) -> String {
    let code = status.to_be_bytes();
    if code.iter().all(|c| (b' '..=b'~').contains(c)) {
        format!("'{}'", String::from_utf8_lossy(&code))
    } else {
        status.to_string()
    }
}

struct TapContext {
    output: SampleSink,
    channels: u32,
    frame_size: u32,
    device_channels: u32,
    /// Null if the device has the format to send
    converter: AudioConverterRef,
    converted: Vec<f32>,
}

impl Drop for TapContext {
    fn drop(&mut self) {
        if !self.converter.is_null() {
            unsafe { AudioConverterDispose(self.converter) };
        }
    }
}

struct ConverterInput<'a> {
    samples: &'a [f32],
    channels: u32,
}

unsafe extern "C-unwind" fn provide_converter_input(
    _converter: AudioConverterRef,
    mut packets: NonNull<u32>,
    mut data: NonNull<AudioBufferList>,
    _description: *mut *mut AudioStreamPacketDescription,
    input: *mut c_void,
) -> i32 {
    let (input, packets, data) = unsafe {
        (
            &mut *input.cast::<ConverterInput>(),
            packets.as_mut(),
            data.as_mut(),
        )
    };
    *packets = (*packets).min(input.samples.len() as u32 / input.channels);
    if *packets == 0 {
        return 0;
    }
    let (chunk, rest) = input.samples.split_at((*packets * input.channels) as usize);
    input.samples = rest;
    data.mNumberBuffers = 1;
    data.mBuffers[0] = AudioBuffer {
        mNumberChannels: input.channels,
        mDataByteSize: size_of_val(chunk) as u32,
        mData: chunk.as_ptr().cast_mut().cast(),
    };
    0
}

/// Runs on CoreAudio's real-time thread: must not allocate, lock or call Objective-C
unsafe extern "C-unwind" fn process_tap_audio(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    _output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    context: *mut c_void,
) -> i32 {
    let context = unsafe { &mut *context.cast::<TapContext>() };
    let input = input.as_ptr();
    let samples = unsafe {
        if (*input).mNumberBuffers > 0 && !(*input).mBuffers[0].mData.is_null() {
            let buffer = (*input).mBuffers[0];
            slice::from_raw_parts(
                buffer.mData.cast::<f32>(),
                buffer.mDataByteSize as usize / size_of::<f32>(),
            )
        } else {
            &[]
        }
    };
    if samples.is_empty() {
        let frames = match context.frame_size {
            0 => 512,
            size => size.min(2048),
        };
        let count = ((frames * context.channels) as usize).min(context.converted.len());
        let silence = &mut context.converted[..count];
        silence.fill(0.0);
        context.output.push(silence);
        return 0;
    }
    if context.converter.is_null() {
        context.output.push(samples);
        return 0;
    }
    let mut source = ConverterInput {
        samples,
        channels: context.device_channels,
    };
    let mut frames = context.converted.len() as u32 / context.channels;
    let mut output = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer {
            mNumberChannels: context.channels,
            mDataByteSize: size_of_val(&context.converted[..]) as u32,
            mData: context.converted.as_mut_ptr().cast(),
        }],
    };
    let status = unsafe {
        AudioConverterFillComplexBuffer(
            context.converter,
            Some(provide_converter_input),
            (&raw mut source).cast(),
            NonNull::from(&mut frames),
            NonNull::from(&mut output),
            ptr::null_mut(),
        )
    };
    let count = ((frames * context.channels) as usize).min(context.converted.len());
    if status == 0 && count > 0 {
        context.output.push(&context.converted[..count]);
    } else {
        context.output.push(samples);
    }
    0
}

/// Mutes the host's speakers while it exists, unless told to play on them
struct SystemTap {
    tap: AudioObjectID,
    device: AudioObjectID,
    io_proc: AudioDeviceIOProcID,
    context: *mut TapContext,
}

impl SystemTap {
    fn start(
        sample_rate: u32,
        frame_size: u32,
        channels: u32,
        plays_on_host: bool,
        output: SampleSink,
    ) -> Option<SystemTap> {
        let mut this = SystemTap {
            tap: kAudioObjectUnknown,
            device: kAudioObjectUnknown,
            io_proc: None,
            context: ptr::null_mut(),
        };
        // Shows the tap in Audio MIDI Setup and HALLab where it's easier to inspect
        let is_private = std::env::var_os("SUNSHINE_PUBLIC_AUDIO_TAP").is_none();
        let uuid = NSUUID::new();
        unsafe {
            // Always use stereo tap - it handles mono by duplicating to left/right channels
            let description = CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &NSArray::new(),
            );
            description.setName(&NSString::from_str(&format!("SunshineAVAudio-Tap-{uuid}")));
            description.setUUID(&uuid);
            description.setPrivate(is_private);
            description.setMuteBehavior(if plays_on_host {
                CATapMuteBehavior::Unmuted
            } else {
                CATapMuteBehavior::Muted
            });
            let status = AudioHardwareCreateProcessTap(Some(&description), &mut this.tap);
            if status != 0 {
                error!(
                    "AudioHardwareCreateProcessTap failed: {}",
                    describe_status(status)
                );
                return None;
            }
        }
        debug!(
            "Process tap created with ID {}, host audio {}",
            this.tap,
            if plays_on_host { "enabled" } else { "muted" }
        );

        this.create_device(&uuid, is_private, sample_rate, frame_size)?;
        let context = this.create_context(sample_rate, frame_size, channels, output)?;
        this.context = Box::into_raw(Box::new(context));
        unsafe {
            let status = AudioDeviceCreateIOProcID(
                this.device,
                Some(process_tap_audio),
                this.context.cast(),
                NonNull::from(&mut this.io_proc),
            );
            if status != 0 {
                error!(
                    "AudioDeviceCreateIOProcID failed: {}",
                    describe_status(status)
                );
                return None;
            }
            let status = AudioDeviceStart(this.device, this.io_proc);
            if status != 0 {
                error!("AudioDeviceStart failed: {}", describe_status(status));
                return None;
            }
        }
        debug!("System tap setup completed successfully!");
        Some(this)
    }

    fn create_device(
        &mut self,
        tap_uuid: &NSUUID,
        is_private: bool,
        sample_rate: u32,
        frame_size: u32,
    ) -> Option<()> {
        let create_dictionary = |entries: &[(&CStr, &AnyObject)]| {
            let (keys, values): (Vec<_>, Vec<_>) = entries
                .iter()
                .map(|(key, value)| (NSString::from_str(&key.to_string_lossy()), *value))
                .unzip();
            let keys: Vec<_> = keys.iter().map(|key| &**key).collect();
            NSDictionary::<NSString, AnyObject>::from_slices(&keys, &values)
        };
        let tap = create_dictionary(&[
            (kAudioSubTapUIDKey, &tap_uuid.UUIDString()),
            (kAudioSubTapDriftCompensationKey, &NSNumber::new_bool(true)),
        ]);
        let properties = create_dictionary(&[
            (
                kAudioAggregateDeviceNameKey,
                &NSString::from_str(&format!("SunshineAggregate-{tap_uuid}")),
            ),
            (
                kAudioAggregateDeviceUIDKey,
                &NSString::from_str(&format!("com.lizardbyte.sunshine.aggregate-{tap_uuid}")),
            ),
            (
                kAudioAggregateDeviceTapListKey,
                &NSArray::from_slice(&[&*tap]),
            ),
            (
                kAudioAggregateDeviceTapAutoStartKey,
                &NSNumber::new_bool(false),
            ),
            (
                kAudioAggregateDeviceIsPrivateKey,
                &NSNumber::new_bool(is_private),
            ),
        ]);
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(
                &*Retained::as_ptr(&properties).cast::<CFDictionary>(),
                NonNull::from(&mut self.device),
            )
        };
        if status != 0 && status != i32::from_be_bytes(*b"ExtA") {
            error!(
                "AudioHardwareCreateAggregateDevice failed: {}",
                describe_status(status)
            );
            return None;
        }
        debug!("Aggregate device created with ID: {}", self.device);
        if self.device != kAudioObjectUnknown {
            let status = set_property(
                self.device,
                kAudioDevicePropertyNominalSampleRate,
                &mut f64::from(sample_rate),
            );
            if status != 0 {
                warn!(
                    "Failed to set aggregate device sample rate: {}",
                    describe_status(status)
                );
            }
            let status = set_property(self.device, kAudioDevicePropertyBufferFrameSize, &mut {
                frame_size
            });
            if status != 0 {
                warn!(
                    "Failed to set aggregate device buffer size: {}",
                    describe_status(status)
                );
            }
        }
        Some(())
    }

    fn create_context(
        &self,
        sample_rate: u32,
        frame_size: u32,
        channels: u32,
        output: SampleSink,
    ) -> Option<TapContext> {
        let device_rate = self
            .get_sample_rate()
            .inspect_err(|e| {
                error!(
                    "Failed to get device sample rate, falling back to client rate ({sample_rate}Hz): {e}"
                );
            })
            .unwrap_or(sample_rate.into());
        let device_channels = self
            .get_input_channels()
            .inspect_err(|e| {
                error!(
                    "Failed to get stream configuration, falling back to client channels ({channels}): {e}"
                );
            })
            .unwrap_or(channels);
        let mut context = TapContext {
            output,
            channels,
            frame_size,
            device_channels,
            converter: ptr::null_mut(),
            // Generous buffer for upsampling scenarios
            converted: vec![0.0; (frame_size * 8 * channels) as usize],
        };
        let needs_conversion = device_rate != f64::from(sample_rate) || device_channels != channels;
        debug!(
            "needsConversion: {needs_conversion} (device: {device_rate}Hz/{device_channels}ch -> client: {sample_rate}Hz/{channels}ch)"
        );
        if needs_conversion {
            let create_format = |sample_rate, channels| AudioStreamBasicDescription {
                mSampleRate: sample_rate,
                mFormatID: kAudioFormatLinearPCM,
                mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
                mBytesPerPacket: size_of::<f32>() as u32 * channels,
                mFramesPerPacket: 1,
                mBytesPerFrame: size_of::<f32>() as u32 * channels,
                mChannelsPerFrame: channels,
                mBitsPerChannel: 32,
                mReserved: 0,
            };
            let status = unsafe {
                AudioConverterNew(
                    NonNull::from(&mut create_format(device_rate, device_channels)),
                    NonNull::from(&mut create_format(sample_rate.into(), channels)),
                    NonNull::from(&mut context.converter),
                )
            };
            if status != 0 {
                error!("AudioConverterNew failed: {}", describe_status(status));
                return None;
            }
        }
        Some(context)
    }

    fn get_sample_rate(&self) -> Result<f64, String> {
        let mut address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyNominalSampleRate,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut rate = 0.0f64;
        let status = unsafe {
            AudioObjectGetPropertyData(
                self.device,
                NonNull::from(&mut address),
                0,
                ptr::null(),
                NonNull::from(&mut (size_of::<f64>() as u32)),
                NonNull::from(&mut rate).cast(),
            )
        };
        match status {
            0 if rate > 0.0 => Ok(rate),
            0 => Err(format!("invalid sample rate {rate}Hz")),
            _ => Err(describe_status(status)),
        }
    }

    fn get_input_channels(&self) -> Result<u32, String> {
        let mut address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyStreamConfiguration,
            mScope: kAudioDevicePropertyScopeInput,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                self.device,
                NonNull::from(&mut address),
                0,
                ptr::null(),
                NonNull::from(&mut size),
            )
        };
        if status != 0 {
            return Err(describe_status(status));
        }
        // The list has as many buffers as the device has streams, u64s align it
        let mut storage = vec![
            0u64;
            (size as usize)
                .max(size_of::<AudioBufferList>())
                .div_ceil(8)
        ];
        let status = unsafe {
            AudioObjectGetPropertyData(
                self.device,
                NonNull::from(&mut address),
                0,
                ptr::null(),
                NonNull::from(&mut size),
                NonNull::from(&mut storage[0]).cast(),
            )
        };
        if status != 0 {
            return Err(describe_status(status));
        }
        let list = unsafe { &*storage.as_ptr().cast::<AudioBufferList>() };
        match list.mBuffers[0].mNumberChannels {
            channels if list.mNumberBuffers > 0 && channels > 0 => Ok(channels),
            _ => Err("no input channels".into()),
        }
    }
}

impl Drop for SystemTap {
    fn drop(&mut self) {
        unsafe {
            if self.io_proc.is_some() {
                AudioDeviceStop(self.device, self.io_proc);
                AudioDeviceDestroyIOProcID(self.device, self.io_proc);
            }
            if self.device != kAudioObjectUnknown {
                AudioHardwareDestroyAggregateDevice(self.device);
            }
            if self.tap != kAudioObjectUnknown {
                AudioHardwareDestroyProcessTap(self.tap);
            }
            if !self.context.is_null() {
                drop(Box::from_raw(self.context));
            }
        }
        debug!("System tap cleanup completed");
    }
}

fn set_property<T>(object: AudioObjectID, selector: u32, value: &mut T) -> i32 {
    let mut address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    unsafe {
        AudioObjectSetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            ptr::null(),
            size_of::<T>() as u32,
            NonNull::from(value).cast(),
        )
    }
}

fn find_microphones() -> Retained<NSArray<AVCaptureDevice>> {
    unsafe {
        AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &NSArray::from_slice(&[AVCaptureDeviceTypeMicrophone, AVCaptureDeviceTypeExternal]),
            AVMediaTypeAudio,
            AVCaptureDevicePosition::Unspecified,
        )
        .devices()
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SloplightSampleDelegate"]
    #[ivars = Mutex<SampleSink>]
    struct SampleDelegate;

    unsafe impl NSObjectProtocol for SampleDelegate {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for SampleDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn capture_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            let mut list: AudioBufferList = unsafe { mem::zeroed() };
            let mut block = ptr::null_mut();
            let status = unsafe {
                sample.audio_buffer_list_with_retained_block_buffer(
                    ptr::null_mut(),
                    &mut list,
                    size_of::<AudioBufferList>(),
                    None,
                    None,
                    0,
                    &mut block,
                )
            };
            // It owns the samples
            let _block = NonNull::new(block).map(|block| unsafe { CFRetained::from_raw(block) });
            let AudioBuffer {
                mData: data,
                mDataByteSize: size,
                ..
            } = list.mBuffers[0];
            if status != 0 || data.is_null() {
                return;
            }
            let samples = unsafe {
                slice::from_raw_parts(data.cast::<f32>(), size as usize / size_of::<f32>())
            };
            self.ivars()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(samples);
        }
    }
);

struct Microphone {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureAudioDataOutput>,
    queue: DispatchRetained<DispatchQueue>,
    /// The output doesn't own it
    _delegate: Retained<SampleDelegate>,
}

impl Microphone {
    fn start(
        device: &AVCaptureDevice,
        sample_rate: u32,
        channels: u32,
        samples: SampleSink,
    ) -> Option<Microphone> {
        let delegate = SampleDelegate::alloc().set_ivars(Mutex::new(samples));
        let delegate: Retained<SampleDelegate> = unsafe { msg_send![super(delegate), init] };
        let queue = DispatchQueue::new(
            "audioSamplingQueue",
            Some(&DispatchQueueAttr::with_qos_class(
                DispatchQueueAttr::SERIAL,
                DispatchQoS::UserInitiated,
                0,
            )),
        );
        unsafe {
            let session = AVCaptureSession::new();
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(device)
                .inspect_err(|e| {
                    error!(
                        "Failed to create audio input from device: {}",
                        e.localizedDescription()
                    );
                })
                .ok()?;
            if !session.canAddInput(&input) {
                error!("Cannot add audio input to capture session");
                return None;
            }
            session.addInput(&input);

            let output = AVCaptureAudioDataOutput::new();
            output.setAudioSettings(Some(&NSDictionary::<NSString, AnyObject>::from_slices(
                &[
                    AVFormatIDKey.unwrap(),
                    AVSampleRateKey.unwrap(),
                    AVNumberOfChannelsKey.unwrap(),
                    AVLinearPCMBitDepthKey.unwrap(),
                    AVLinearPCMIsFloatKey.unwrap(),
                    AVLinearPCMIsNonInterleaved.unwrap(),
                ],
                &[
                    &NSNumber::new_u32(kAudioFormatLinearPCM),
                    &NSNumber::new_u32(sample_rate),
                    &NSNumber::new_u32(channels),
                    &NSNumber::new_u32(32),
                    &NSNumber::new_bool(true),
                    &NSNumber::new_bool(false),
                ],
            )));
            output.setSampleBufferDelegate_queue(
                Some(ProtocolObject::from_ref(&*delegate)),
                Some(&queue),
            );
            if !session.canAddOutput(&output) {
                error!("Cannot add audio output to capture session");
                return None;
            }
            session.addOutput(&output);
            session.startRunning();
            info!("Audio capture session started successfully");
            Some(Microphone {
                session,
                output,
                queue,
                _delegate: delegate,
            })
        }
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        unsafe {
            self.session.stopRunning();
            self.output.setSampleBufferDelegate_queue(None, None);
        }
        self.queue.exec_sync(|| {});
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_audio_open(
    sink: *const c_char,
    channels: c_int,
    sample_rate: u32,
    frame_size: u32,
    plays_on_host: bool,
) -> *mut AudioCapture {
    autoreleasepool(|_| {
        AudioCapture::open(
            &to_str(sink),
            channels as u32,
            sample_rate,
            frame_size,
            plays_on_host,
        )
        .map_or(ptr::null_mut(), |capture| Box::into_raw(Box::new(capture)))
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_audio_free(capture: *mut AudioCapture) {
    autoreleasepool(|_| drop(unsafe { Box::from_raw(capture) }));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_audio_read(
    capture: *mut AudioCapture,
    samples: *mut f32,
    count: usize,
) -> bool {
    if count == 0 {
        return true;
    }
    unsafe { (*capture).read(slice::from_raw_parts_mut(samples, count)) }
}
