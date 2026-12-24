/**
 * @file src/rust_win_capture.h
 * @brief The Windows screen capture in crates/server. Windows only.
 */
#pragma once

#include "rust.h"

extern "C" {
  struct rust_win_adapter_t {
    std::int32_t high;
    std::uint32_t low;
  };

  struct rust_win_adapter_info_t {
    rust_win_adapter_t id;
    rust_str_t description;
    rust_str_t pnp_id;  ///< empty if it isn't known
    std::uint32_t vendor_id;
    std::uint32_t device_id;
    std::uint64_t dedicated_video_memory;
    std::uint64_t shared_system_memory;
  };

  using rust_win_write_adapter_t = void (*)(void *context, const rust_win_adapter_info_t *adapter);

  // Compiles the shaders in the folder
  bool rust_win_capture_init(const char *shaders);
  void rust_win_capture_list_adapters(void *context, rust_win_write_adapter_t write);
  // The configured one, or with prefer_any the one with the most memory if none is.
  // Returns a platf::adapter_resolution_status_e and writes a resolved one.
  int rust_win_capture_resolve_adapter(bool prefer_any, void *context, rust_win_write_adapter_t write);
  int rust_win_capture_resolve_output_adapter(rust_str_t output, void *context, rust_win_write_adapter_t write);
  // Writes the name of the first output that can be captured, if there is one
  void rust_win_capture_find_output(void *context, rust_write_bytes_t write);
  // One write for each output that can be captured
  void rust_win_capture_list_outputs(void *context, rust_write_bytes_t write);
  void rust_win_capture_get_adapter_name(void *context, rust_write_bytes_t write);
}
