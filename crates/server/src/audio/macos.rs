use objc2::rc::autoreleasepool;

use super::{Request, SAMPLE_RATE, Sample, get_settings};
use crate::macos::audio::AudioCapture;

pub struct Control;

impl Control {
    pub fn open() -> Option<Self> {
        Some(Control)
    }

    pub fn get_sinks(&self) -> Option<Vec<String>> {
        Some(vec![String::new()])
    }

    pub fn set_sink(&self, _sink: &str, _capture_only: bool) -> bool {
        true
    }

    pub fn restore(&self, _sink: &str) {}

    pub fn open_microphone(&self, request: &Request) -> Option<Microphone> {
        let channels = request.mapping.len();
        let capture = autoreleasepool(|_| {
            AudioCapture::open(
                &get_settings().sink,
                channels as u32,
                SAMPLE_RATE as u32,
                request.frame_size as u32,
                request.host_audio,
            )
        })?;
        Some(Microphone {
            capture,
            samples: request.frame_size * channels,
        })
    }
}

pub struct Microphone {
    capture: AudioCapture,
    samples: usize,
}

impl Microphone {
    pub fn sample(&mut self) -> Sample {
        let mut frame = vec![0.0; self.samples];
        if self.capture.read(&mut frame) {
            Sample::Frame(frame)
        } else {
            Sample::Timeout
        }
    }
}
