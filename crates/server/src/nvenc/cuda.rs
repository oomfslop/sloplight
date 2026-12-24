//! Input from a CUDA buffer in a context the caller has, filled on its stream

use std::ffi::c_void;
use std::ptr;

use log::{error, info, warn};

use super::sdk::{self, Cuda, RegisterResource, Session};

pub struct Input {
    cuda: Option<Cuda>,
    context: *mut c_void,
    stream: *mut c_void,
    buffer: u64,
    pitch: usize,
    /// Whether NVENC itself waits for the stream
    is_synchronized: bool,
}

/// Has the CUDA context current on this thread
pub struct Context(unsafe extern "system" fn(*mut *mut c_void) -> i32);

impl Drop for Context {
    fn drop(&mut self) {
        let mut popped = ptr::null_mut();
        if unsafe { (self.0)(&mut popped) } != 0 {
            error!("NvEnc: couldn't restore the previous CUDA context");
        }
    }
}

impl Input {
    pub fn new(context: *mut c_void, stream: *mut c_void) -> Self {
        Self {
            cuda: Cuda::load(),
            context,
            stream,
            buffer: 0,
            pitch: 0,
            is_synchronized: false,
        }
    }

    pub fn enter(&self) -> Option<Context> {
        let cuda = self.cuda.as_ref()?;
        if unsafe { (cuda.push_context)(self.context) } != 0 {
            error!("NvEnc: couldn't make the CUDA context current");
            return None;
        }
        Some(Context(cuda.pop_context))
    }

    pub fn get_device(&self) -> (i32, *mut c_void) {
        (sdk::DEVICE_CUDA, self.context)
    }

    pub fn open_device(&mut self, _format: i32) -> Option<(i32, *mut c_void)> {
        Some(self.get_device())
    }

    pub fn get_event(&self) -> *mut c_void {
        ptr::null_mut()
    }

    pub fn wait_for_event(&self, _timeout_ms: u32) -> bool {
        false
    }

    pub fn create_surface(&mut self, resource: &mut RegisterResource) -> Option<()> {
        let bytes_per_sample = match resource.format {
            sdk::FORMAT_NV12 => 1,
            sdk::FORMAT_P010 => 2,
            format => {
                error!("NvEnc: native CUDA input format is not supported: {format}");
                return None;
            }
        };
        let cuda = self.cuda.as_ref()?;
        let result = unsafe {
            (cuda.allocate_pitched)(
                &mut self.buffer,
                &mut self.pitch,
                resource.width as usize * bytes_per_sample,
                (resource.height + resource.height / 2) as usize,
                16,
            )
        };
        if result != 0 {
            error!("NvEnc: couldn't allocate the CUDA input surface: error {result}");
            self.buffer = 0;
            return None;
        }
        resource.kind = sdk::RESOURCE_CUDA_POINTER;
        resource.pitch = self.pitch as u32;
        resource.resource = self.buffer as *mut c_void;
        Some(())
    }

    /// The input must not move after this
    pub fn synchronize_with(&mut self, session: &Session) {
        match session.set_cuda_stream(&mut self.stream) {
            Some(Ok(())) => {
                self.is_synchronized = true;
                info!("NvEnc: CUDA input/output stream synchronization enabled");
            }
            Some(Err(e)) => warn!(
                "NvEnc: couldn't associate the CUDA conversion stream; using a CPU synchronization fallback: {e}"
            ),
            None => {}
        }
    }

    pub fn synchronize(&self) -> bool {
        if self.is_synchronized {
            return true;
        }
        let is_done = self
            .cuda
            .as_ref()
            .is_some_and(|cuda| unsafe { (cuda.synchronize_stream)(self.stream) } == 0);
        if !is_done {
            error!("NvEnc: CUDA color-conversion stream synchronization failed");
        }
        is_done
    }

    /// Waits for copies into the buffer that weren't encoded, destroying the session alone doesn't
    pub fn finish_conversion(&self) -> bool {
        let Some(cuda) = &self.cuda else {
            return true;
        };
        let is_done = self.stream.is_null()
            || self
                .enter()
                .is_some_and(|_context| unsafe { (cuda.synchronize_stream)(self.stream) } == 0);
        if !is_done {
            error!("NvEnc: couldn't finish CUDA conversion before teardown");
        }
        is_done
    }

    pub fn get_buffer(&self) -> (u64, usize) {
        (self.buffer, self.pitch)
    }

    /// The driver may still use it
    pub fn abandon_buffer(&mut self) {
        self.buffer = 0;
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        if self.buffer == 0 {
            return;
        }
        let (Some(_context), Some(cuda)) = (self.enter(), &self.cuda) else {
            return;
        };
        if unsafe { (cuda.free)(self.buffer) } != 0 {
            error!("NvEnc: couldn't free the CUDA input surface");
        }
    }
}
