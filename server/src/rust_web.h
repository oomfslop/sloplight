/**
 * @file src/rust_web.h
 * @brief The web UI, GameStream server, pairing and tray parts of the server's Rust library.
 */
#pragma once

#include "rust.h"

#include <exception>
#include <string>
#include <string_view>

#include <nlohmann/json.hpp>

extern "C" {
  // Runs an offline recovery command of the process's command line and returns its exit code, -1 for
  // any other command line
  int rust_recovery_run();
  bool rust_is_prerelease(const char *version);

  // Loads the host's certificate, or creates one, and the web UI credentials
  bool rust_servers_init();
  // Loads the paired clients and the host's identity; does nothing under FRESH_STATE
  bool rust_servers_load_state();
  // The servers run until rust_stop_service, null if they can't start
  void *rust_webui_start();
#ifdef _WIN32
  void *rust_nvhttp_start();
#else
  void *rust_nvhttp_start(const rust_nvhttp_platform_t *platform);
#endif
  // Announces the host over mDNS until rust_stop_service
  void *rust_publish_service(const char *host_name);
  // Maps the ports on the router until rust_stop_service, null unless UPnP is on
  void *rust_map_ports();

  // Where a browser on this machine opens the web UI
  void rust_webui_get_url(const char *path, void *context, rust_write_bytes_t write);
  std::uint16_t rust_webui_get_port();

  // assets is SUNSHINE_ASSETS_DIR
  void rust_apps_init(const char *assets);

  struct rust_tray_platform_t {
#ifndef _WIN32
    void (*open_url)(const char *url);
#endif
    void (*restart)();
    void (*exit)(int code);
  };

  // icons: the folder of the icons on Windows, the prefix of their theme names on Linux
  void rust_tray_start(const rust_tray_platform_t *platform, const char *icons);
  void rust_tray_stop();
}

inline void rust_pass_string(void *context, rust_write_bytes_t write, std::string_view value) {
  write(context, reinterpret_cast<const std::uint8_t *>(value.data()), value.size());
}

// Passes the query's JSON, or on failure its message and returns false
template<nlohmann::json (*Query)(const std::string &input)>
bool rust_run_query(rust_str_t input, void *context, rust_write_bytes_t write) {
  try {
    rust_pass_string(context, write, Query({input.data, input.length}).dump());
    return true;
  } catch (const std::exception &e) {
    rust_pass_string(context, write, e.what());
  } catch (...) {
    rust_pass_string(context, write, "Internal server error");
  }
  return false;
}
