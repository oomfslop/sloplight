/**
 * @file src/rust_platform.h
 * @brief Declarations for the system services of Linux and macOS written in Rust.
 */
#pragma once

#include "rust.h"

extern "C" {
  // False if there is no way to capture
  bool rust_platform_init();
  void rust_platform_get_appdata(void *context, rust_write_bytes_t write);
  void rust_platform_get_host_name(void *context, rust_write_bytes_t write);
  void rust_platform_open_url(const char *url);
  // Starts the process again once it exits, unless it's the machine host
  void rust_platform_restart_on_exit();
}
