use std::{
    ffi::{c_char, c_int, c_void},
    ptr,
};

use crate::{
    limelight::{
        AudioRendererCallbacks, DecodeUnit, DecoderRendererCallbacks, OpusMultistreamConfiguration,
    },
    platform::limelog,
};

static mut VIDEO_FILE: *mut libc::FILE = ptr::null_mut();
static mut AUDIO_FILE: *mut libc::FILE = ptr::null_mut();

static mut REAL_DR_CALLBACKS: DecoderRendererCallbacks = DecoderRendererCallbacks {
    setup: None,
    start: None,
    stop: None,
    cleanup: None,
    submit_decode_unit: None,
    capabilities: 0,
};
static mut REAL_AR_CALLBACKS: AudioRendererCallbacks = AudioRendererCallbacks {
    init: None,
    start: None,
    stop: None,
    cleanup: None,
    decode_and_play_sample: None,
    capabilities: 0,
};

unsafe extern "C" fn rec_dr_setup(
    video_format: c_int,
    width: c_int,
    height: c_int,
    redraw_rate: c_int,
    context: *mut c_void,
    dr_flags: c_int,
) -> c_int {
    if context.is_null() {
        limelog!(c"Video recording will not be enabled - file path not specified in drContext!\n");
    } else {
        let file = unsafe { libc::fopen(context.cast(), c"wb".as_ptr()) };
        if file.is_null() {
            return -1;
        }
        unsafe { VIDEO_FILE = file };
    }

    unsafe {
        REAL_DR_CALLBACKS.setup.unwrap()(
            video_format,
            width,
            height,
            redraw_rate,
            ptr::null_mut(),
            dr_flags,
        )
    }
}

unsafe extern "C" fn rec_dr_cleanup() {
    unsafe {
        if !VIDEO_FILE.is_null() {
            libc::fclose(VIDEO_FILE);
            VIDEO_FILE = ptr::null_mut();
        }

        REAL_DR_CALLBACKS.cleanup.unwrap()();
    }
}

unsafe extern "C" fn rec_dr_submit_decode_unit(decode_unit: *mut DecodeUnit) -> c_int {
    unsafe {
        if !VIDEO_FILE.is_null() {
            let mut entry = (*decode_unit).buffer_list;
            while let Some(e) = entry.as_ref() {
                libc::fwrite(e.data.cast(), 1, e.length as usize, VIDEO_FILE);
                entry = e.next;
            }
        }

        REAL_DR_CALLBACKS.submit_decode_unit.unwrap()(decode_unit)
    }
}

unsafe extern "C" fn rec_ar_init(
    audio_configuration: c_int,
    opus_config: *mut OpusMultistreamConfiguration,
    context: *mut c_void,
    ar_flags: c_int,
) -> c_int {
    if context.is_null() {
        limelog!(c"Audio recording will not be enabled - file path not specified in arContext!\n");
    } else {
        let file = unsafe { libc::fopen(context.cast(), c"wb".as_ptr()) };
        if file.is_null() {
            return -1;
        }
        unsafe { AUDIO_FILE = file };
    }

    unsafe {
        REAL_AR_CALLBACKS.init.unwrap()(audio_configuration, opus_config, ptr::null_mut(), ar_flags)
    }
}

unsafe extern "C" fn rec_ar_cleanup() {
    unsafe {
        if !AUDIO_FILE.is_null() {
            libc::fclose(AUDIO_FILE);
            AUDIO_FILE = ptr::null_mut();
        }

        REAL_AR_CALLBACKS.cleanup.unwrap()();
    }
}

unsafe extern "C" fn rec_ar_decode_and_play_sample(sample_data: *mut c_char, sample_length: c_int) {
    unsafe {
        if !AUDIO_FILE.is_null() {
            libc::fwrite(sample_data.cast(), 1, sample_length as usize, AUDIO_FILE);
        }

        REAL_AR_CALLBACKS.decode_and_play_sample.unwrap()(sample_data, sample_length);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setRecorderCallbacks(
    dr_callbacks: *mut DecoderRendererCallbacks,
    ar_callbacks: *mut AudioRendererCallbacks,
) {
    let (dr, ar) = unsafe { (&mut *dr_callbacks, &mut *ar_callbacks) };
    unsafe {
        REAL_DR_CALLBACKS = *dr;
        REAL_AR_CALLBACKS = *ar;
    }

    dr.setup = Some(rec_dr_setup);
    dr.cleanup = Some(rec_dr_cleanup);
    dr.submit_decode_unit = Some(rec_dr_submit_decode_unit);

    ar.init = Some(rec_ar_init);
    ar.cleanup = Some(rec_ar_cleanup);
    ar.decode_and_play_sample = Some(rec_ar_decode_and_play_sample);
}
