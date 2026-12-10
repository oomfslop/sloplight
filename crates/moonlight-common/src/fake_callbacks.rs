use std::ffi::{c_char, c_int, c_ushort, c_void};

use crate::limelight::{
    AudioRendererCallbacks, ConnectionListenerCallbacks, DR_OK, DecodeUnit,
    DecoderRendererCallbacks, OpusMultistreamConfiguration,
};

unsafe extern "C" fn fake_dr_setup(
    _video_format: c_int,
    _width: c_int,
    _height: c_int,
    _redraw_rate: c_int,
    _context: *mut c_void,
    _dr_flags: c_int,
) -> c_int {
    0
}
unsafe extern "C" fn fake_dr_start() {}
unsafe extern "C" fn fake_dr_stop() {}
unsafe extern "C" fn fake_dr_cleanup() {}
unsafe extern "C" fn fake_dr_submit_decode_unit(_decode_unit: *mut DecodeUnit) -> c_int {
    DR_OK
}

static mut FAKE_DR_CALLBACKS: DecoderRendererCallbacks = DecoderRendererCallbacks {
    setup: Some(fake_dr_setup),
    start: Some(fake_dr_start),
    stop: Some(fake_dr_stop),
    cleanup: Some(fake_dr_cleanup),
    submit_decode_unit: Some(fake_dr_submit_decode_unit),
    capabilities: 0,
};

unsafe extern "C" fn fake_ar_init(
    _audio_configuration: c_int,
    _opus_config: *mut OpusMultistreamConfiguration,
    _context: *mut c_void,
    _ar_flags: c_int,
) -> c_int {
    0
}
unsafe extern "C" fn fake_ar_start() {}
unsafe extern "C" fn fake_ar_stop() {}
unsafe extern "C" fn fake_ar_cleanup() {}
unsafe extern "C" fn fake_ar_decode_and_play_sample(
    _sample_data: *mut c_char,
    _sample_length: c_int,
) {
}

static mut FAKE_AR_CALLBACKS: AudioRendererCallbacks = AudioRendererCallbacks {
    init: Some(fake_ar_init),
    start: Some(fake_ar_start),
    stop: Some(fake_ar_stop),
    cleanup: Some(fake_ar_cleanup),
    decode_and_play_sample: Some(fake_ar_decode_and_play_sample),
    capabilities: 0,
};

unsafe extern "C" fn fake_cl_stage_starting(_stage: c_int) {}
unsafe extern "C" fn fake_cl_stage_complete(_stage: c_int) {}
unsafe extern "C" fn fake_cl_stage_failed(_stage: c_int, _error_code: c_int) {}
unsafe extern "C" fn fake_cl_connection_started() {}
unsafe extern "C" fn fake_cl_connection_terminated(_error_code: c_int) {}
unsafe extern "C" fn fake_cl_log_message(_format: *const c_char, _args: ...) {}
unsafe extern "C" fn fake_cl_rumble(
    _controller_number: c_ushort,
    _low_freq_motor: c_ushort,
    _high_freq_motor: c_ushort,
) {
}
unsafe extern "C" fn fake_cl_connection_status_update(_connection_status: c_int) {}
unsafe extern "C" fn fake_cl_set_hdr_mode(_enabled: bool) {}
unsafe extern "C" fn fake_cl_rumble_triggers(
    _controller_number: u16,
    _left_trigger_motor: u16,
    _right_trigger_motor: u16,
) {
}
unsafe extern "C" fn fake_cl_set_motion_event_state(
    _controller_number: u16,
    _motion_type: u8,
    _report_rate_hz: u16,
) {
}
unsafe extern "C" fn fake_cl_set_adaptive_triggers(
    _controller_number: u16,
    _event_flags: u8,
    _type_left: u8,
    _type_right: u8,
    _left: *mut u8,
    _right: *mut u8,
) {
}
unsafe extern "C" fn fake_cl_set_controller_led(_controller_number: u16, _r: u8, _g: u8, _b: u8) {}

static mut FAKE_CL_CALLBACKS: ConnectionListenerCallbacks = ConnectionListenerCallbacks {
    stage_starting: Some(fake_cl_stage_starting),
    stage_complete: Some(fake_cl_stage_complete),
    stage_failed: Some(fake_cl_stage_failed),
    connection_started: Some(fake_cl_connection_started),
    connection_terminated: Some(fake_cl_connection_terminated),
    log_message: Some(fake_cl_log_message),
    rumble: Some(fake_cl_rumble),
    connection_status_update: Some(fake_cl_connection_status_update),
    set_hdr_mode: Some(fake_cl_set_hdr_mode),
    rumble_triggers: Some(fake_cl_rumble_triggers),
    set_motion_event_state: Some(fake_cl_set_motion_event_state),
    set_controller_led: Some(fake_cl_set_controller_led),
    set_adaptive_triggers: Some(fake_cl_set_adaptive_triggers),
    controller_haptics: None,
    host_cursor: None,
};

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fixupMissingCallbacks(
    dr_callbacks: *mut *mut DecoderRendererCallbacks,
    ar_callbacks: *mut *mut AudioRendererCallbacks,
    cl_callbacks: *mut *mut ConnectionListenerCallbacks,
) {
    match unsafe { (*dr_callbacks).as_mut() } {
        None => unsafe { *dr_callbacks = &raw mut FAKE_DR_CALLBACKS },
        Some(dr) => {
            dr.setup.get_or_insert(fake_dr_setup);
            dr.start.get_or_insert(fake_dr_start);
            dr.stop.get_or_insert(fake_dr_stop);
            dr.cleanup.get_or_insert(fake_dr_cleanup);
            dr.submit_decode_unit
                .get_or_insert(fake_dr_submit_decode_unit);
        }
    }

    match unsafe { (*ar_callbacks).as_mut() } {
        None => unsafe { *ar_callbacks = &raw mut FAKE_AR_CALLBACKS },
        Some(ar) => {
            ar.init.get_or_insert(fake_ar_init);
            ar.start.get_or_insert(fake_ar_start);
            ar.stop.get_or_insert(fake_ar_stop);
            ar.cleanup.get_or_insert(fake_ar_cleanup);
            ar.decode_and_play_sample
                .get_or_insert(fake_ar_decode_and_play_sample);
        }
    }

    match unsafe { (*cl_callbacks).as_mut() } {
        None => unsafe { *cl_callbacks = &raw mut FAKE_CL_CALLBACKS },
        Some(cl) => {
            cl.stage_starting.get_or_insert(fake_cl_stage_starting);
            cl.stage_complete.get_or_insert(fake_cl_stage_complete);
            cl.stage_failed.get_or_insert(fake_cl_stage_failed);
            cl.connection_started
                .get_or_insert(fake_cl_connection_started);
            cl.connection_terminated
                .get_or_insert(fake_cl_connection_terminated);
            cl.log_message.get_or_insert(fake_cl_log_message);
            cl.rumble.get_or_insert(fake_cl_rumble);
            cl.connection_status_update
                .get_or_insert(fake_cl_connection_status_update);
            cl.set_hdr_mode.get_or_insert(fake_cl_set_hdr_mode);
            cl.rumble_triggers.get_or_insert(fake_cl_rumble_triggers);
            cl.set_motion_event_state
                .get_or_insert(fake_cl_set_motion_event_state);
            cl.set_controller_led
                .get_or_insert(fake_cl_set_controller_led);
            cl.set_adaptive_triggers
                .get_or_insert(fake_cl_set_adaptive_triggers);
        }
    }
}
