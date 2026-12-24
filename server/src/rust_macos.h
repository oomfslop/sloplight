/**
 * @file src/rust_macos.h
 * @brief Declarations for the macOS platform layer written in Rust.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Without the screen capture permission it asks for it and returns false
  bool rust_macos_init();
  // Whether the permission was there at rust_macos_init
  bool rust_macos_is_screen_capture_allowed();

  void rust_macos_get_appdata(void *context, rust_write_bytes_t write);
  void rust_macos_get_host_name(void *context, rust_write_bytes_t write);
  void rust_macos_get_mac_address(const char *address, void *context, rust_write_bytes_t write);
  void rust_macos_open_url(const char *url);
  // An atexit handler
  void rust_macos_restart();

  struct rust_macos_qos_t;
  rust_macos_qos_t *rust_macos_enable_socket_qos(int socket, bool is_ipv6, bool is_video, bool dscp_tagging);
  void rust_macos_disable_socket_qos(rust_macos_qos_t *qos);

  struct rust_macos_focus_t;
  // Null if there is nothing to do
  rust_macos_focus_t *rust_macos_focus_start(const rust_str_t *dirs, std::size_t count, int attempts, int timeout_secs, bool exit_on_first);
  void rust_macos_focus_stop(rust_macos_focus_t *focus);

  // Passes every name separately
  void rust_macos_display_names(void *context, rust_write_bytes_t write);

  struct rust_macos_frame_t {
    void *pixels;  ///< CVPixelBufferRef
    std::uint8_t *data;
    int width;
    int height;
    int row_pitch;
  };

  void rust_macos_frame_free(rust_macos_frame_t *frame);

  struct rust_macos_capture_t;
  rust_macos_capture_t *rust_macos_capture_new(const char *display_name, int frame_rate, int *width, int *height);
  void rust_macos_capture_free(rust_macos_capture_t *capture);
  // Both apply to the next run
  void rust_macos_capture_set_pixel_format(const rust_macos_capture_t *capture, std::uint32_t pixel_format);
  void rust_macos_capture_set_size(const rust_macos_capture_t *capture, int width, int height);
  // Calls on_frame, which takes the frame, on another thread until it returns false
  bool rust_macos_capture_run(const rust_macos_capture_t *capture, void *context, bool (*on_frame)(void *context, rust_macos_frame_t *frame));

  struct rust_macos_audio_t;
  // Taps the system's audio if the sink is empty
  rust_macos_audio_t *rust_macos_audio_open(const char *sink, int channels, std::uint32_t sample_rate, std::uint32_t frame_size, bool plays_on_host);
  void rust_macos_audio_free(rust_macos_audio_t *audio);
  // False on a timeout, with silence
  bool rust_macos_audio_read(rust_macos_audio_t *audio, float *samples, std::size_t count);

  struct rust_macos_input_t;
  rust_macos_input_t *rust_macos_input_new(const char *display_name);
  void rust_macos_input_free(rust_macos_input_t *input);
  void rust_macos_input_press_key(rust_macos_input_t *input, std::uint16_t key, bool release);
  void rust_macos_input_move_mouse(rust_macos_input_t *input, int delta_x, int delta_y);
  void rust_macos_input_move_mouse_to(rust_macos_input_t *input, float x, float y);
  void rust_macos_input_press_mouse(rust_macos_input_t *input, int button, bool release);
  void rust_macos_input_scroll(rust_macos_input_t *input, int distance, bool horizontal);
}
