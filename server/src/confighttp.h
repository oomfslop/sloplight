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
}  // namespace confighttp
