/**
 * @file src/rust_linux_capture.h
 * @brief Declarations for the Linux screen capture written in Rust.
 */
#pragma once

#include "rust.h"

#include <array>

extern "C" {
  enum class rust_linux_capture_source_e : int {
    x11,
    wlr,
    kms,
    portal,
    kwin,
    gamescope,
  };

  // Until when to look for outputs, on the steady clock
  struct rust_linux_capture_bound_t {
    std::uint64_t deadline_ns;
    void *context;
    bool (*is_allowed)(void *context);
  };

  struct rust_linux_kms_config_t {
    const char *active_output;
    bool needs_cuda_import;
    bool is_nvenc_forced;
    bool skips_nvidia;
    bool avoids_non_atomic;  ///< Another capture works better for drivers without atomic mode-setting
    bool is_sandboxed;  ///< AppImage and Flatpak can't have the capability
    // Writes to the video timing trace, false if it can't
    bool (*trace)(const char *record, std::size_t length);
  };

  using rust_linux_add_dmabuf_t = void (*)(void *formats, std::uint32_t fourcc, const std::uint64_t *modifiers, std::size_t count);

  struct rust_linux_capture_config_t {
    const char *display_name;
    const char *render_device;  ///< The GPU that allocates buffers for the compositor
    int width;
    int height;
    int rate_numerator;
    int rate_denominator;
    bool wants_hdr;
    bool is_elevated;  ///< The process has capabilities it may drop later
    const char *application_id;
    void *context;
    // Adds which of the formats the encoder can import from a compositor, false without EGL
    bool (*query_dmabufs)(void *context, void *wayland_display, const std::uint32_t *fourccs, std::size_t count, void *formats, rust_linux_add_dmabuf_t add);
    rust_linux_kms_config_t kms;
  };

  // Passes every name separately. The bound may be null
  void rust_linux_capture_names(rust_linux_capture_source_e source, const rust_linux_capture_config_t *config, const rust_linux_capture_bound_t *bound, void *context, rust_write_bytes_t write);

  // Whether the compositor of the session is the one of this source
  bool rust_linux_capture_is_available(rust_linux_capture_source_e source);
  // Uses the X11 display of the session too. Only once Gamescope is available
  void rust_linux_import_gamescope_x11_display();

  struct rust_linux_capture_info_t {
    int offset_x, offset_y;
    int env_width, env_height;
    int env_logical_width, env_logical_height;
    int width, height;
    int logical_width, logical_height;
    // These are valid while the capture is
    void *wayland_display;  ///< Of the compositor that fills surfaces
    int image_offset_x, image_offset_y;  ///< Where the output is in its surfaces
    int renderer;  ///< The GPU that encodes, -1 for any
    const char *renderer_path;
    const char *output_name;
    bool refuses_hdr;
  };

  // Pixels an image owns
  struct rust_linux_pixels_t;
  rust_linux_pixels_t *rust_linux_pixels_new();
  void rust_linux_pixels_free(rust_linux_pixels_t *pixels);

  struct rust_linux_cursor_t {
    int x, y;
    int width, height;
    int source_width, source_height;
    std::uint64_t serial;  ///< Of the pixels
    const std::uint8_t *pixels;
    std::size_t length;
  };

  struct rust_linux_frame_t {
    rust_linux_pixels_t *pixels;  ///< Swapped with those of the image, null for a DMA-BUF
    // The callee sets these, the width and the height if it copies a DMA-BUF, to get the cursor blended
    std::uint8_t *data;
    int row_pitch;
    int fds[4];  ///< The callee owns these; -1 for none
    std::uint32_t pitches[4];
    std::uint32_t offsets[4];
    int width;
    int height;
    std::uint32_t fourcc;
    std::uint64_t modifier;
    bool requires_direct_import;  ///< Never copy it through the CPU
    std::uint64_t timestamp_ns;
    std::uint64_t host_processing_ns;  ///< 0 for none
    const rust_linux_cursor_t *cursor;  ///< Null if hidden
    const std::uint16_t (*gamma)[3];
    std::size_t gamma_length;
    std::uint64_t gamma_serial;
  };

  // The statuses are platf::capture_e
  struct rust_linux_frames_t {
    void *context;
    bool keeps_surfaces;  ///< Images take over DMA-BUFs instead of copying them
    bool (*has_cursor)(void *context);
    // Takes a free image, false once the capture has to end
    bool (*pull)(void *context);
    int (*fill)(void *context, rust_linux_frame_t *frame);
    // Passes the pulled image on, or that there is no new frame; false once the capture has to end.
    // The pacing time is 0 for none
    bool (*push)(void *context, bool is_captured, std::uint64_t pacing_ns);
  };

  // IPv4 addresses are mapped to IPv6
  struct rust_address_t {
    std::array<std::uint8_t, 16> bytes;
    std::uint32_t scope;
  };
  // The outbound speed for a route, zero if it isn't an active full-duplex wired link
  std::uint64_t rust_get_routed_link(rust_address_t source, rust_address_t target, std::uint32_t *interface, void *context, rust_write_bytes_t write_name);

  struct rust_linux_capture_t;
  rust_linux_capture_t *rust_linux_capture_open(rust_linux_capture_source_e source, const rust_linux_capture_config_t *config, rust_linux_capture_info_t *info);
  void rust_linux_capture_free(rust_linux_capture_t *capture);
  int rust_linux_capture_run(const rust_linux_capture_t *capture, const rust_linux_frames_t *frames);
  bool rust_linux_capture_is_event_driven(const rust_linux_capture_t *capture);
  void rust_linux_capture_request_refresh(const rust_linux_capture_t *capture);
  bool rust_linux_capture_commit_pending_metadata(const rust_linux_capture_t *capture);
  bool rust_linux_capture_is_hdr(const rust_linux_capture_t *capture);
  // Writes SS_HDR_METADATA, false without HDR
  bool rust_linux_capture_get_hdr_metadata(const rust_linux_capture_t *capture, void *metadata);
}
