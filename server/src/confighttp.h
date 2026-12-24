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

  // Takes no input; {sessions}
  nlohmann::json list_rtsp_sessions(const std::string &input);

  // Callers that perform a read-modify-write transaction of the apps file should hold this
  // recursive mutex from the initial read through refresh.
  std::recursive_mutex &apps_file_mutex();

}  // namespace confighttp
