/**
 * What the programs that run in the desktop session use of the server's Rust library.
 */
#pragma once

#include <cstddef>
#include <cstdint>
#include <string>

extern "C" {
  using rust_write_bytes_t = void (*)(void *context, const std::uint8_t *data, std::size_t length);

  struct rust_str_t {
    const char *data;
    std::size_t length;
  };

  // Writes {roots, games: [{app_id, installed, name, install_dir, library_path, proton_path, launch_os, working_dir,
  // command, broker_command}]}: the default Steam roots and their installed games with their direct and broker commands
  void rust_steam_discover(void *context, rust_write_bytes_t write);
  // Writes the machine-host command delegating a direct launch to the desktop session, empty for an invalid policy:
  // {provider, limit_millihz, preset, always_show_graph, limiter_method, smooth_motion, smooth_motion_graphics_queue,
  // hdr, wayland_hdr_compatibility, proton_dualsense_compatibility, playstation_controller_attached}
  void rust_steam_session_launch_command(std::uint32_t app_id, const char *policy, void *context, rust_write_bytes_t write);
  // Writes the install directory of a "steam" or "lutris" game, empty if not found
  void rust_provider_get_directory(const char *provider, std::uint64_t id, void *context, rust_write_bytes_t write);
  // The session's catalog scanner: provider [id]
  int rust_provider_scan(int argc, const char *const *argv);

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
}

inline void rust_write_string(void *context, const std::uint8_t *data, std::size_t length) {
  static_cast<std::string *>(context)->assign(reinterpret_cast<const char *>(data), length);
}
