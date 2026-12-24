/**
 * @file src/rust_win_capture.h
 * @brief The Windows screen capture in crates/server. Windows only.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Compiles the shaders in the folder
  bool rust_win_capture_init(const char *shaders);
  // One write for each output that can be captured
  void rust_win_capture_list_outputs(void *context, rust_write_bytes_t write);
}
