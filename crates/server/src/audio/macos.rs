use std::ffi::c_void;
use std::{ptr, slice};

use super::{Request, SAMPLE_RATE, Sample, platform};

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
        let microphone = unsafe {
            (platform().open_microphone)(
                request.mapping.as_ptr(),
                request.mapping.len() as i32,
                SAMPLE_RATE as u32,
                request.frame_size as u32,
                request.continuous,
                request.host_audio,
            )
        };
        (!microphone.is_null()).then_some(Microphone {
            microphone,
            samples: request.frame_size * request.mapping.len(),
        })
    }
}

pub struct Microphone {
    microphone: *mut c_void,
    samples: usize,
}

impl Microphone {
    pub fn sample(&mut self) -> Sample {
        let mut samples = ptr::null();
        match unsafe { (platform().sample)(self.microphone, &mut samples) } {
            0 => Sample::Frame(unsafe { slice::from_raw_parts(samples, self.samples) }.to_vec()),
            1 => Sample::Reinit,
            2 => Sample::Timeout,
            _ => Sample::Stop,
        }
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        unsafe { (platform().free_microphone)(self.microphone) };
    }
}
