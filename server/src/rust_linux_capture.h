/**
 * @file src/rust_linux_capture.h
 * @brief Declarations for the Linux screen capture written in Rust.
 */
#pragma once

#include "rust.h"

extern "C" {
  enum class rust_linux_capture_source_e : int {
    x11,
    wlr,
  };

  // Until when to look for outputs, on the steady clock
  struct rust_linux_capture_bound_t {
    std::uint64_t deadline_ns;
    void *context;
    bool (*is_allowed)(void *context);
  };

  // Passes every name separately. The bound may be null
  void rust_linux_capture_names(rust_linux_capture_source_e source, const rust_linux_capture_bound_t *bound, void *context, rust_write_bytes_t write);

  struct rust_linux_capture_config_t {
    const char *display_name;
    const char *render_device;  ///< The GPU that allocates buffers for the compositor
    int rate_numerator;
    int rate_denominator;
  };

  struct rust_linux_capture_info_t {
    int offset_x, offset_y;
    int env_width, env_height;
    int env_logical_width, env_logical_height;
    int width, height;
    int logical_width, logical_height;
    void *wayland_display;  ///< Of the compositor that fills surfaces, valid while the capture is
  };

  // Pixels an image owns
  struct rust_linux_pixels_t;
  rust_linux_pixels_t *rust_linux_pixels_new();
  void rust_linux_pixels_free(rust_linux_pixels_t *pixels);

  struct rust_linux_frame_t {
    rust_linux_pixels_t *pixels;  ///< Swapped with those of the image, null for a DMA-BUF
    std::uint8_t *data;
    int row_pitch;
    int fds[4];  ///< The callee owns these; -1 for none
    std::uint32_t pitches[4];
    std::uint32_t offsets[4];
    int width;
    int height;
    std::uint32_t fourcc;
    std::uint64_t modifier;
    std::uint64_t timestamp_ns;
  };

  // The statuses are platf::capture_e
  struct rust_linux_frames_t {
    void *context;
    bool (*has_cursor)(void *context);
    // Takes a free image, false once the capture has to end
    bool (*pull)(void *context);
    int (*fill)(void *context, rust_linux_frame_t *frame);
    // Passes the pulled image on, or that there is no new frame; false once the capture has to end
    bool (*push)(void *context, bool is_captured);
  };

  struct rust_linux_capture_t;
  rust_linux_capture_t *rust_linux_capture_open(rust_linux_capture_source_e source, const rust_linux_capture_config_t *config, rust_linux_capture_info_t *info);
  void rust_linux_capture_free(rust_linux_capture_t *capture);
  int rust_linux_capture_run(const rust_linux_capture_t *capture, const rust_linux_frames_t *frames);
}
