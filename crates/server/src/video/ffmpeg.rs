//! FFmpeg's structures that the video code owns

#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::all
)]
pub mod sys;

/// A reference to one of FFmpeg's reference counted buffers
pub struct Buffer(*mut sys::AVBufferRef);

unsafe impl Send for Buffer {}

impl Buffer {
    /// Takes the reference over, None for a null one
    ///
    /// # Safety
    /// The pointer is null or a reference nothing else frees.
    pub unsafe fn from_raw(buffer: *mut sys::AVBufferRef) -> Option<Self> {
        (!buffer.is_null()).then_some(Self(buffer))
    }

    pub fn as_ptr(&self) -> *mut sys::AVBufferRef {
        self.0
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe { sys::av_buffer_unref(&mut self.0) };
    }
}

/// A frame with what it references
pub struct Frame(*mut sys::AVFrame);

unsafe impl Send for Frame {}

impl Frame {
    pub fn into_raw(self) -> *mut sys::AVFrame {
        std::mem::ManuallyDrop::new(self).0
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { sys::av_frame_free(&mut self.0) };
    }
}
