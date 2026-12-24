/**
 * @file src/rust_video.h
 * @brief C ABI of the video code in crates/server.
 */
#pragma once

#include "rust.h"

#include <cstddef>
#include <cstdint>

extern "C" {
  // input::touch_port_t
  struct rust_video_touch_port_t {
    int offset_x;
    int offset_y;
    int width;
    int height;
    int env_width;
    int env_height;
    float client_offset_x;
    float client_offset_y;
    float inverse_scale;
    float logical_scale;
    int env_logical_width;
    int env_logical_height;
    std::uint64_t generation;
    std::uint64_t sequence;
    bool valid;
    rust_str_t output;
  };

  // Of HEVC and AV1 1 is unsupported, 2 is 8 bits and 3 is HDR too; of PyroWave 2 is supported.
  // 0 is unknown.
  struct rust_video_modes_t {
    int hevc;
    int av1;
    int pyrowave;
    bool yuv444[3][2];  ///< H.264, HEVC, AV1, with 8 and with 10 bits
    bool invalidates_references;
  };

  // True if an encoder works, probed or from the cache. Not while a stream runs.
  bool rust_video_probe_encoders();
  // These two are for the current settings and GPU
  bool rust_video_has_attempted_probe();
  bool rust_video_has_successful_probe();
  bool rust_video_has_failed_probe();
  // What the current GPU can do, with its identity. False if that isn't known; probe finds out.
  bool rust_video_get_advertised_modes(bool probe, rust_video_modes_t *modes, void *context, rust_write_bytes_t write_adapter);
#ifdef _WIN32
  // Returns whether the encoders are known
  bool rust_video_probe_at_startup(bool (*is_streaming)());
#endif

  // Below 0 opens the current one again
  void rust_video_switch_display(int index);
  void rust_video_toggle_cursor();
}
