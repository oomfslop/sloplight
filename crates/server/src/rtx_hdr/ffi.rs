//! For the C++ converter

use std::ffi::{c_int, c_void};
use std::ptr;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::core::Interface as _;

use super::{LivePeak, Runtime, Source, TrueHdr, Values, get_live_peak};
use crate::http::RawStr;

#[repr(C)]
struct RawFrameState {
    is_enabled: bool,
    is_app_visible: bool,
    contrast: c_int,
    saturation: c_int,
    middle_gray: c_int,
    peak_brightness: c_int,
    sdr_white_nits: f32,
    source: RawStr,
    foreground: RawStr,
}

#[unsafe(no_mangle)]
extern "C" fn rust_rtx_hdr_create() -> *mut Runtime {
    Box::into_raw(Box::new(Runtime::new()))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_rtx_hdr_free(runtime: *mut Runtime) {
    drop(unsafe { Box::from_raw(runtime) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_rtx_hdr_update(
    runtime: *mut Runtime,
    display: *const RECT,
    out: *mut RawFrameState,
) {
    let state = unsafe { &mut *runtime }.update(unsafe { *display });
    let raw = RawFrameState {
        is_enabled: state.values.is_enabled,
        is_app_visible: state.is_app_visible,
        contrast: state.values.contrast,
        saturation: state.values.saturation,
        middle_gray: state.values.middle_gray,
        peak_brightness: state.values.peak_brightness,
        sdr_white_nits: state.values.sdr_white_nits,
        source: state.values.source.get_name().into(),
        foreground: state.foreground.into(),
    };
    unsafe { out.write(raw) };
}

#[unsafe(no_mangle)]
extern "C" fn rust_rtx_hdr_get_live_peak() -> LivePeak {
    get_live_peak()
}

#[unsafe(no_mangle)]
extern "C" fn rust_truehdr_create() -> *mut TrueHdr {
    Box::into_raw(Box::new(TrueHdr::new()))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_truehdr_free(converter: *mut TrueHdr) {
    drop(unsafe { Box::from_raw(converter) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_truehdr_poll(converter: *mut TrueHdr, device: *mut c_void) -> bool {
    let device = unsafe { ID3D11Device::from_raw_borrowed(&device) };
    device.is_some_and(|device| unsafe { &mut *converter }.poll(device))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_truehdr_convert(
    converter: *mut TrueHdr,
    device: *mut c_void,
    input: *mut c_void,
    contrast: c_int,
    saturation: c_int,
    middle_gray: c_int,
    peak_brightness: c_int,
) -> *mut c_void {
    let device = unsafe { ID3D11Device::from_raw_borrowed(&device) };
    let input = unsafe { ID3D11Texture2D::from_raw_borrowed(&input) };
    let Some((device, input)) = device.zip(input) else {
        return ptr::null_mut();
    };
    let values = Values {
        is_enabled: true,
        contrast,
        saturation,
        middle_gray,
        // C++ does the compensation for higher ones
        peak_brightness: peak_brightness.min(1000),
        source: Source::None,
        ..Values::default()
    };
    unsafe { &mut *converter }
        .convert(device, input, &values)
        .and_then(|converted| {
            unsafe { converted.view.GetResource() }.map_err(|_| super::Error::Failed)
        })
        // The view keeps it alive
        .map_or(ptr::null_mut(), |texture| texture.as_raw())
}
