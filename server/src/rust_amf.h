/**
 * @file src/rust_amf.h
 * @brief Declarations for the native AMF encoder in crates/server.
 */
#pragma once

#include "amf/amf_encoder.h"

#include <cstddef>
#include <cstdint>

#include <d3d11.h>

extern "C" {
  struct rust_amf_encoder_t;

  struct rust_amf_stream_t {
    int width;
    int height;
    int framerate;
    int framerate_num;
    int framerate_den;
    int bitrate_kbps;
    int slices_per_frame;
    int reference_frames;
    int video_format;
    int colorspace;  ///< video::colorspace_e
    bool full_range;
    bool ten_bit;
    bool p010;  ///< else NV12 textures
    bool intra_refresh;
    bool vrr_low_latency;
  };

  // The amd_* settings, -1 if unset
  struct rust_amf_settings_t {
    int usage;
    int quality_preset;
    int rate_control;
    int preanalysis;
    int vbaq;
    int coder;
    int enforce_hrd;
    int qvbr_quality_level;
    int ltr_frames;
    int input_queue_size;
    int smart_access_video;
    int low_latency_mode;
    int high_motion_quality_boost;
    int av1_screen_content;
    int av1_latency_mode;
    int av1_tiles;
  };

  struct rust_amf_encode_result_t {
    bool accepted;
    bool fatal;
    std::int64_t since_accepted_ns;
  };

  using rust_amf_write_frame_t = void (*)(void *context, const std::uint8_t *data, std::size_t length, std::uint64_t index, bool idr, bool after_rfi);

  // Null on failure, whose stage failure then has. One thread at a time uses an encoder.
  rust_amf_encoder_t *rust_amf_create(ID3D11Device *device, const rust_amf_stream_t *stream, const rust_amf_settings_t *settings, amf::lifecycle::initialization_failure_e *failure);
  void rust_amf_destroy(rust_amf_encoder_t *encoder);
  rust_amf_encode_result_t rust_amf_encode(rust_amf_encoder_t *encoder, std::uint64_t frame, bool force_idr, void *context, rust_amf_write_frame_t write);
  rust_amf_encode_result_t rust_amf_drain_output(rust_amf_encoder_t *encoder, std::uint32_t timeout_ms, void *context, rust_amf_write_frame_t write);
  bool rust_amf_has_output_due(rust_amf_encoder_t *encoder);
  bool rust_amf_has_completed_output(rust_amf_encoder_t *encoder);
  bool rust_amf_has_retained_tail(rust_amf_encoder_t *encoder);
  bool rust_amf_begin_drain(rust_amf_encoder_t *encoder);
  bool rust_amf_invalidate(rust_amf_encoder_t *encoder, std::uint64_t first, std::uint64_t last);
  bool rust_amf_set_bitrate(rust_amf_encoder_t *encoder, int bitrate_kbps);
  bool rust_amf_set_hdr_metadata(rust_amf_encoder_t *encoder, const amf::amf_hdr_metadata *metadata);  ///< null removes it
  ID3D11Texture2D *rust_amf_get_input_texture(rust_amf_encoder_t *encoder);
  ID3D11Texture2D *rust_amf_acquire_input(rust_amf_encoder_t *encoder);  ///< null if none got free
  void rust_amf_cancel_input(rust_amf_encoder_t *encoder);
}
