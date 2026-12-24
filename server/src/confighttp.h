/**
 * @file src/confighttp.h
 * @brief Declarations for the web UI's platform state.
 */
#pragma once

#include <string>

#include <nlohmann/json.hpp>

namespace confighttp {
  // Before the apps are loaded
  void init();
  // Runs the web UI until shutdown
  void start();

  // Takes no input; {sessions}
  nlohmann::json list_rtsp_sessions(const std::string &input);
}  // namespace confighttp
