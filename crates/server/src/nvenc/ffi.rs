//! For the C++ converter

use std::ffi::{c_int, c_void};

use super::{Encoder, HdrMetadata, Input, Stream};
use crate::settings;

type WriteFrame = unsafe extern "C" fn(
    context: *mut c_void,
    data: *const u8,
    length: usize,
    index: u64,
    idr: bool,
    after_rfi: bool,
);

/// The context and the stream must outlive the encoder
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_new(context: *mut c_void, stream: *mut c_void) -> *mut Encoder {
    Box::into_raw(Box::new(Encoder::new(Input::new(context, stream))))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_initialize(
    encoder: *mut Encoder,
    stream: *const Stream,
    hdr: *const HdrMetadata,
) -> bool {
    let settings = settings::get().video.nv;
    unsafe { (*encoder).initialize(&*stream, &settings, hdr.as_ref().copied()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_free(encoder: *mut Encoder) {
    drop(unsafe { Box::from_raw(encoder) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_encode(
    encoder: *mut Encoder,
    frame: u64,
    force_idr: bool,
    context: *mut c_void,
    write: WriteFrame,
) {
    unsafe { &mut *encoder }.encode(frame, force_idr, |data, index, idr, after_rfi| unsafe {
        write(context, data.as_ptr(), data.len(), index, idr, after_rfi);
    });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_invalidate(encoder: *mut Encoder, first: u64, last: u64) -> bool {
    unsafe { &mut *encoder }.invalidate(first, last)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_set_bitrate(encoder: *mut Encoder, bitrate_kbps: c_int) -> bool {
    unsafe { &mut *encoder }.set_bitrate(bitrate_kbps)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_set_hdr_metadata(encoder: *mut Encoder, hdr: *const HdrMetadata) {
    unsafe { (*encoder).set_hdr_metadata(*hdr) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_get_input_buffer(encoder: *mut Encoder, pitch: *mut usize) -> u64 {
    let (buffer, buffer_pitch) = unsafe { &*encoder }.input.get_buffer();
    unsafe { pitch.write(buffer_pitch) };
    buffer
}

/// False if the driver may still use the encoder's CUDA resources
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_close(encoder: *mut Encoder) -> bool {
    let encoder = unsafe { &mut *encoder };
    encoder.input.finish_conversion() && encoder.close()
}
