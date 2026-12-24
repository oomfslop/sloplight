/**
 * @file src/rust_win_platform.h
 * @brief What C++ asks of the Windows platform code in crates/server.
 */
#pragma once

#include <cstdint>

struct _GUID;

extern "C" {
  void rust_win_log_version();

  // Removes the virtual displays a previous run left behind, unless something streams
  void rust_virtual_display_clean_up_at_startup(bool (*is_streaming)());
  void rust_virtual_display_stop_recovery();
  void rust_virtual_display_join_recovery();
  void rust_virtual_display_close();

}
