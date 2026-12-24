/**
 * @file src/rust_linux_capture.h
 * @brief Declarations for the Linux screen capture written in Rust.
 */
#pragma once

#include "rust.h"


extern "C" {
  // Finds how to capture, false if there is no way
  bool rust_linux_capture_select();
  // Whether a managed virtual display is captured
  bool rust_linux_capture_is_managed();
  // Writes every name separately
  void rust_linux_capture_get_names(void *context, rust_write_bytes_t write);
  // Adds a line to the video timing trace
  void rust_linux_timing_trace_write(const char *record, std::size_t length);
  // After a config was applied
  void rust_linux_rtx_hdr_update_settings();
  // Critical for a capture, else high
  void rust_linux_set_thread_priority(bool critical);

}
