/**
 * @file src/rust_games.h
 * @brief Frame limiting and game tracking written in Rust (crates/server).
 */
#pragma once

#include "rust.h"

#ifdef _WIN32
  #include <winsock2.h>
  #include <windows.h>
#endif

extern "C" {
#ifdef __linux__
  // For the desktop session's helpers. The PIDs of an installed Steam or Lutris game, 4 bytes each
  void rust_games_find_processes(const char *provider, const char *id, const char *directory, void *context, rust_write_bytes_t write);
  // Writes the processes before Big Picture starts, nothing if they can't be told apart later
  void rust_games_save_big_picture_baseline(void *context, rust_write_bytes_t write);

  struct rust_games_stopped_t {
    std::size_t terminate_sent;
    std::size_t kill_sent;
    std::size_t skipped;
    bool complete;
  };

  // Stops the games started since the baseline. False if it's invalid.
  bool rust_games_stop_big_picture(rust_str_t baseline, rust_games_stopped_t *result);

  struct rust_mangohud_limit_t {
    rust_str_t provider;
    std::uint32_t limit_millihz;
    rust_str_t preset;
    bool always_show_graph;
    bool early;
  };

  // Writes the limit for a Steam app from the desktop session, where the directory must be private already
  bool rust_mangohud_write_session_state(std::uint32_t app_id, const rust_mangohud_limit_t *limit);
  void rust_mangohud_remove_session_state(std::uint32_t app_id);
#elif defined(_WIN32)
  void rust_nvprefs_restore_undo();
  void rust_nvprefs_apply(bool opengl_vulkan_on_dxgi, bool high_power_mode);
  // Restores the global profile for good; a failure leaves the undo file for the next startup
  void rust_nvprefs_shutdown();

  void rust_nvcp_restore_left_overrides();
  bool rust_nvcp_is_available();

  // Refines send timestamps for frames captured from the GDI device until stopped
  void *rust_present_timing_start(const wchar_t *device_name);
  void rust_present_timing_stop(void *stamper);

  // Calls apply from its own thread, until stopped, when the display starts or stops showing a game
  void *rust_activity_start(const char *display_name, const RECT *display, std::uint32_t desktop_fps, std::uint32_t game_fps, void *context, bool (*apply)(void *context, std::uint32_t fps));
  void rust_activity_stop(void *monitor);

  struct rust_stream_adapter_t {
    bool resolved;
    std::uint32_t vendor_id;
    rust_str_t description;
    rust_str_t status;
  };

  // Window handles, 8 bytes each
  void rust_focus_find_game_windows(rust_str_t directory, void *context, rust_write_bytes_t write);
  bool rust_focus_is_foreground(std::uint64_t window);
  bool rust_focus_activate(std::uint64_t window, void *context, bool (*is_cancelled)(void *context));

  // Ending the streams must recheck is_authorized once it has waited for anything
  void rust_hotkeys_start_end_stream();
  void rust_hotkeys_stop_end_stream();
#endif

#ifdef _WIN32
  struct rust_frame_limiter_platform_t {
    bool (*has_nvidia_gpu)();
    // The adapter that renders the stream's display
    void (*resolve_adapter)(bool uses_virtual_display, void *context, void (*write)(void *context, const rust_stream_adapter_t *adapter));
  };

  void rust_frame_limiter_init(const rust_frame_limiter_platform_t *platform);
#endif

#if defined(_WIN32) || defined(__linux__)

#endif
}
