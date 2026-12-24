/**
 * @file src/rust_linux_capture.h
 * @brief Declarations for the Linux screen capture written in Rust.
 */
#pragma once

#include "rust.h"

#include <array>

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

  // IPv4 addresses are mapped to IPv6
  struct rust_address_t {
    std::array<std::uint8_t, 16> bytes;
    std::uint32_t scope;
  };
  // The outbound speed for a route, zero if it isn't an active full-duplex wired link
  std::uint64_t rust_get_routed_link(rust_address_t source, rust_address_t target, std::uint32_t *interface, void *context, rust_write_bytes_t write_name);
}
