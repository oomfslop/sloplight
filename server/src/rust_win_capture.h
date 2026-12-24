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

  struct rust_win_capture_host_t {
    // platf::resolve_adapter: writes the description, and returns the status if it's not a unique one
    const char *(*resolve_adapter)(rust_str_t name, rust_str_t pnp_id, rust_win_adapter_t *adapter, void *context, rust_write_bytes_t write);
  };

  // Compiles the shaders in the folder, too
  bool rust_win_capture_init(const rust_win_capture_host_t *host, const char *shaders);
  // The first output that can be captured, of the adapter if it isn't null
  bool rust_win_capture_find_output(const rust_win_adapter_t *required, rust_win_adapter_t *adapter, void *context, rust_write_bytes_t write);
  // One write for each output that can be captured
  void rust_win_capture_list_outputs(void *context, rust_write_bytes_t write);
  // -1 if it isn't known
  int rust_win_capture_is_output_hdr(const char *output);
  // The one the WGC helper last captured on, with the output it was for
  bool rust_win_capture_get_last_wgc_adapter(rust_win_adapter_t *adapter, void *context, rust_write_bytes_t write);
  void rust_win_capture_get_adapter_name(void *context, rust_write_bytes_t write);
  bool rust_win_capture_have_adapters_changed();
  bool rust_win_capture_uses_wgc_by_default();
}
