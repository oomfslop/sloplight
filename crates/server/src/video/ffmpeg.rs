//! FFmpeg's structures that the video code owns

#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::all
)]
pub mod sys;

#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::all
)]
#[cfg(target_os = "linux")]
pub mod linux;

pub fn describe_error(code: i32) -> String {
    let mut text = [0; 64];
    unsafe {
        sys::av_strerror(code, text.as_mut_ptr(), text.len());
        std::ffi::CStr::from_ptr(text.as_ptr())
    }
    .to_string_lossy()
    .into_owned()
}

pub struct Context(*mut sys::AVCodecContext);

unsafe impl Send for Context {}

impl Context {
    pub fn new(codec: *const sys::AVCodec) -> Option<Self> {
        let context = unsafe { sys::avcodec_alloc_context3(codec) };
        (!context.is_null()).then_some(Self(context))
    }
}

impl std::ops::Deref for Context {
    type Target = sys::AVCodecContext;

    fn deref(&self) -> &sys::AVCodecContext {
        unsafe { &*self.0 }
    }
}

impl std::ops::DerefMut for Context {
    fn deref_mut(&mut self) -> &mut sys::AVCodecContext {
        unsafe { &mut *self.0 }
    }
}

impl Drop for Context {
    /// Doesn't drain the encoder, which could wait for the driver forever
    fn drop(&mut self) {
        unsafe { sys::avcodec_free_context(&mut self.0) };
    }
}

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

    /// Another reference to the buffer, None for a null one
    ///
    /// # Safety
    /// The pointer is null or a valid reference.
    pub unsafe fn reference(buffer: *mut sys::AVBufferRef) -> Option<Self> {
        if buffer.is_null() {
            return None;
        }
        unsafe { Self::from_raw(sys::av_buffer_ref(buffer)) }
    }

    pub fn as_ptr(&self) -> *mut sys::AVBufferRef {
        self.0
    }

    pub fn into_raw(self) -> *mut sys::AVBufferRef {
        std::mem::ManuallyDrop::new(self).0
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
    pub fn new() -> Option<Self> {
        let frame = unsafe { sys::av_frame_alloc() };
        (!frame.is_null()).then_some(Self(frame))
    }

    #[cfg(target_os = "macos")]
    pub fn into_raw(self) -> *mut sys::AVFrame {
        std::mem::ManuallyDrop::new(self).0
    }
}

impl std::ops::Deref for Frame {
    type Target = sys::AVFrame;

    fn deref(&self) -> &sys::AVFrame {
        unsafe { &*self.0 }
    }
}

impl std::ops::DerefMut for Frame {
    fn deref_mut(&mut self) -> &mut sys::AVFrame {
        unsafe { &mut *self.0 }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { sys::av_frame_free(&mut self.0) };
    }
}

pub struct Packet(*mut sys::AVPacket);

unsafe impl Send for Packet {}

impl Packet {
    pub fn new() -> Option<Self> {
        let packet = unsafe { sys::av_packet_alloc() };
        (!packet.is_null()).then_some(Self(packet))
    }

    pub fn as_ptr(&self) -> *mut sys::AVPacket {
        self.0
    }

    pub fn get_data(&self) -> &[u8] {
        let packet = unsafe { &*self.0 };
        if packet.size <= 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(packet.data, packet.size as usize) }
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        unsafe { sys::av_packet_free(&mut self.0) };
    }
}

pub struct Dictionary(pub *mut sys::AVDictionary);

impl Dictionary {
    pub fn new() -> Self {
        Self(std::ptr::null_mut())
    }

    pub fn set(&mut self, name: &str, value: &str) {
        let to_c_string =
            |text: &str| std::ffi::CString::new(text.replace('\0', "")).unwrap_or_default();
        let (name, value) = (to_c_string(name), to_c_string(value));
        unsafe { sys::av_dict_set(&mut self.0, name.as_ptr(), value.as_ptr(), 0) };
    }
}

impl Drop for Dictionary {
    fn drop(&mut self) {
        unsafe { sys::av_dict_free(&mut self.0) };
    }
}
