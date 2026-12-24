//! Offsets in NVIDIA's nvEncodeAPI.h and cuda.h, on 64 bits

use std::mem::offset_of;

use super::*;

macro_rules! assert_offsets {
    ($($name:ident { $($field:ident: $offset:literal,)* })*) => {
        const _: () = {
            $($(assert!(offset_of!($name, $field) == $offset);)*)*
        };
    };
}

// The same in API 11.0 to 13.0
assert_offsets! {
    Vui {
        signal_type_present: 8,
        video_format: 12,
        full_range: 16,
        colour_description_present: 20,
        primaries: 24,
        transfer: 28,
        matrix: 32,
        chroma_location_present: 36,
        chroma_location_top: 40,
        chroma_location_bottom: 44,
        bitstream_restriction: 48,
    }
    H264Config {
        flags: 0,
        idr_period: 8,
        entropy_coding: 44,
        intra_refresh_period: 52,
        intra_refresh_count: 56,
        max_reference_frames: 60,
        slice_mode: 64,
        slice_mode_data: 68,
        vui: 72,
        chroma_format: 192,
        l0_reference_frames: 204,
        output_bit_depth: 212,
        input_bit_depth: 216,
    }
    HevcConfig {
        max_cu_size: 12,
        flags: 16,
        idr_period: 20,
        intra_refresh_period: 24,
        intra_refresh_count: 28,
        max_reference_frames: 32,
        slice_mode: 52,
        slice_mode_data: 56,
        vui: 64,
        l0_reference_frames: 184,
        output_bit_depth: 200,
        input_bit_depth: 204,
    }
    Av1Config {
        level: 0,
        flags: 16,
        idr_period: 20,
        max_reference_frames: 32,
        tile_columns: 36,
        tile_rows: 40,
        primaries: 68,
        transfer: 72,
        matrix: 76,
        full_range: 80,
        chroma_sample_position: 84,
        forward_references: 104,
        output_bit_depth: 112,
        input_bit_depth: 116,
    }
    RateControl {
        mode: 4,
        average_bitrate: 20,
        max_bitrate: 24,
        vbv_buffer_size: 28,
        flags: 36,
        min_qp_inter_p: 40,
        min_qp_intra: 48,
        low_delay_key_frame_scale: 92,
        qp_map_mode: 96,
        multi_pass: 100,
    }
    Config {
        profile: 4,
        gop_length: 20,
        frame_interval_p: 24,
        rate_control: 40,
        codec: 168,
    }
    PresetConfig {
        config: 8,
    }
    InitializeParams {
        codec: 4,
        preset: 20,
        width: 36,
        height: 40,
        display_width: 44,
        display_height: 48,
        framerate_num: 52,
        framerate_den: 56,
        enable_async: 60,
        enable_picture_type_decision: 64,
        flags: 68,
        config: 88,
        tuning: 136,
    }
    Reconfigure {
        initialize: 8,
    }
    OpenSession {
        device_type: 4,
        device: 8,
        api_version: 24,
    }
    CapsParam {
        capability: 4,
    }
    EventParams {
        event: 8,
    }
    CreateBitstream {
        bitstream: 16,
    }
    MapInput {
        registered: 16,
        resource: 24,
        format: 32,
    }
    Picture {
        width: 4,
        height: 8,
        flags: 16,
        timestamp: 24,
        input: 40,
        bitstream: 48,
        event: 56,
        format: 64,
        structure: 68,
        codec: 80,
    }
    MasteringDisplay {
        green: 0,
        blue: 4,
        red: 8,
        white: 12,
        max_luma: 16,
        min_luma: 20,
    }
    ContentLightLevel {
        max_content: 0,
        max_frame_average: 2,
    }
    LockBitstream {
        flags: 4,
        bitstream: 8,
        size: 36,
        timestamp: 40,
        data: 56,
        picture_type: 64,
        average_qp: 72,
    }
    RegisterResource {
        kind: 4,
        width: 8,
        height: 12,
        pitch: 16,
        resource: 24,
        registered: 32,
        format: 40,
    }
    FunctionList {
        get_codec_count: 16,
        get_codecs: 40,
        get_capability: 64,
        get_preset_config: 88,
        initialize: 96,
        create_bitstream: 120,
        destroy_bitstream: 128,
        encode: 136,
        lock_bitstream: 144,
        unlock_bitstream: 152,
        register_event: 192,
        unregister_event: 200,
        map_input: 208,
        unmap_input: 216,
        destroy: 224,
        invalidate_reference: 232,
        open_session: 240,
        register_resource: 248,
        unregister_resource: 256,
        reconfigure: 264,
        get_last_error: 304,
        set_cuda_streams: 312,
        get_preset_config_ex: 320,
    }
}

#[cfg(windows)]
assert_offsets! {
    CudaCopy {
        source_type: 16,
        source_array: 40,
        destination_type: 72,
        destination_device: 88,
        destination_pitch: 104,
        width_in_bytes: 112,
        height: 120,
    }
}

const _: () = {
    // Major, minor, resetEncoder in NV_ENC_RECONFIGURE_PARAMS, qpDeltaMap in NV_ENC_PIC_PARAMS
    let expected = [
        (13, 0, 1808, 1712),
        (12, 2, 1808, 1712),
        (12, 1, 1816, 1712),
        (12, 0, 1816, 1712),
        (11, 0, 1816, 1696),
    ];
    let mut i = 0;
    while i < APIS.len() {
        let (major, minor, reconfigure_flags, qp_map) = expected[i];
        let api = &APIS[i];
        assert!(api.major == major && api.minor == minor);
        assert!(api.reconfigure_flags_offset == reconfigure_flags);
        assert!(api.qp_map_offset == qp_map);
        i += 1;
    }
};
