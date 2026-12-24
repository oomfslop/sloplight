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
  // How many nanoseconds to add to the time of a frame composed that long ago
  std::int64_t rust_present_timing_refine(std::int64_t age_ns);

  // Calls apply from its own thread, until stopped, when the display starts or stops showing a game
  void *rust_activity_start(const char *display_name, const RECT *display, std::uint32_t desktop_fps, std::uint32_t game_fps, void *context, bool (*apply)(void *context, std::uint32_t fps));
  void rust_activity_stop(void *monitor);

  struct rust_stream_adapter_t {
    bool resolved;
    std::uint32_t vendor_id;
    rust_str_t description;
    rust_str_t status;
  };

  struct rust_foreground_t {
    bool has_active_app;
    bool matches_active_app;
    bool fullscreen_on_capture_display;
    rust_str_t foreground_exe;
    rust_str_t active_app_exe;
    rust_str_t active_app_name;
    rust_str_t source;
  };

  // The foreground app, matched to the running one. The display is null when it isn't known.
  void rust_activity_get_foreground(const RECT *display, void *context, void (*write)(void *context, const rust_foreground_t *foreground));

  // Window handles, 8 bytes each
  void rust_focus_find_game_windows(rust_str_t directory, void *context, rust_write_bytes_t write);
  bool rust_focus_is_foreground(std::uint64_t window);
  bool rust_focus_activate(std::uint64_t window, void *context, bool (*is_cancelled)(void *context));

  // Ending the streams must recheck is_authorized once it has waited for anything
  void rust_hotkeys_start_end_stream(void (*terminate_streams)(const void *context, bool (*is_authorized)(const void *context)));
  void rust_hotkeys_stop_end_stream();
#endif

#if defined(_WIN32) || defined(__linux__)
  struct rust_frame_limiter_platform_t {
  #ifdef _WIN32
    bool (*has_nvidia_gpu)();
    // The adapter that renders the stream's display
    void (*resolve_adapter)(bool uses_virtual_display, void *context, void (*write)(void *context, const rust_stream_adapter_t *adapter));
  #else
    // Whether the host itself runs in a Wayland session
    bool (*is_wayland)();
    bool (*is_gamescope_selected)();
  #endif
  };

  void rust_frame_limiter_init(const rust_frame_limiter_platform_t *platform);

  struct rust_frame_limiter_stream_t {
    int fps;
    std::uint32_t display_refresh_millihz;  ///< the client's exact display refresh, 0 to use the fps
    int lossless_rtss_limit;  ///< 0 for none
    int lossless_target_fps;  ///< 0 for none
    rust_str_t frame_generation_provider;
    bool frame_generation_enabled;
    bool lossless_scaling_framegen;
    bool uses_virtual_display;
  #ifdef __linux__
    bool is_10_bit;
    bool prefers_sdr_10bit;
    bool forces_sdr;
  #endif
  };

  // Resolves how the stream is limited once rust_frame_limiter_start is called
  void rust_frame_limiter_set_stream(const rust_frame_limiter_stream_t *stream);
  void rust_frame_limiter_start();
  void rust_frame_limiter_stop(bool keep_rtss_running);
#endif
}
