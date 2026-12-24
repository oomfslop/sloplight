/**
 * @file src/rust_win_platform.h
 * @brief What C++ asks of the Windows platform code in crates/server.
 */
#pragma once

#include <cstddef>
#include <cstdint>

#include "rust.h"

struct _GUID;

extern "C" {
  void rust_win_log_version();
  void rust_win_get_host_name(void *context, rust_write_bytes_t write);
  // Starts us again once we exit, unless the service does
  void rust_win_restart_on_exit();
  void rust_open_url(const char *url);

  // Shuts us down with the session, Windows or our console
  void rust_session_monitor_start(void (*exit)(int code));
  void rust_session_monitor_stop();

  // Writes the clipboard's formats to stdout, for the server that started us as the signed-in user
  int rust_clipboard_run_reader(std::size_t max_bytes);

  // Makes the registration match the settings
  void rust_vulkan_hdr_layer_reconcile();

  // Removes the virtual displays a previous run left behind, unless something streams
  void rust_virtual_display_clean_up_at_startup(bool (*is_streaming)());
  void rust_virtual_display_stop_recovery();
  void rust_virtual_display_join_recovery();
  void rust_virtual_display_close();

}
