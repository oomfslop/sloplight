/**
 * @file src/confighttp.h
 * @brief Declarations for the configuration HTTP server.
 */
#pragma once

// standard includes
#include <mutex>
#include <string>
#include <string_view>

// third-party includes
#include <nlohmann/json.hpp>

// local includes
#include "config_http_policy.h"
#include "rust.h"

namespace confighttp {

  constexpr auto PORT_HTTPS = policy::https_port_offset;

  std::string get_web_ui_url(std::string_view path = {});
  // Before the apps are loaded
  void init();
  void start();

  inline void pass_string(void *context, rust_write_bytes_t write, std::string_view value) {
    write(context, reinterpret_cast<const std::uint8_t *>(value.data()), value.size());
  }

  // Passes the query's JSON, or on failure its message and returns false
  template<nlohmann::json (*Query)(const std::string &input)>
  bool run(rust_str_t input, void *context, rust_write_bytes_t write) {
    try {
      pass_string(context, write, Query({input.data, input.length}).dump());
      return true;
    } catch (const std::exception &e) {
      pass_string(context, write, e.what());
    } catch (...) {
      pass_string(context, write, "Internal server error");
    }
    return false;
  }

  // Writes the apps file and refreshes the client-visible app cache/list
  // Sorts entries by name for a stable UI.
  // Callers that perform a read-modify-write transaction should hold this
  // recursive mutex from the initial read through refresh.
  std::recursive_mutex &apps_file_mutex();
  void refresh_client_apps_cache(const nlohmann::json &file_tree);

  // Web UI queries take the query parameters of a GET as a JSON object, else the request body,
  // and throw the message of a bad request.
  nlohmann::json get_steam_status(const std::string &input);
  nlohmann::json get_steam_games(const std::string &input);
  nlohmann::json sync_steam(const std::string &input);
  nlohmann::json launch_steam(const std::string &input);
  nlohmann::json get_lutris_status(const std::string &input);
  nlohmann::json get_lutris_games(const std::string &input);
  nlohmann::json sync_lutris(const std::string &input);
  nlohmann::json launch_lutris(const std::string &input);
#if defined(_WIN32) || defined(__linux__)
  nlohmann::json get_frame_limiter(const std::string &input);
#endif
#ifdef _WIN32
  nlohmann::json get_rtss(const std::string &input);
  nlohmann::json get_lossless_scaling(const std::string &input);
#endif

}  // namespace confighttp
