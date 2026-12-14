/**
 * @file src/nvhttp.h
 * @brief Declarations for the nvhttp (GameStream) server.
 */
// macros
#pragma once

// standard includes
#include <chrono>
#include <cstdint>
#include <functional>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <unordered_map>

// local includes
#include "rust.h"

/**
 * @brief Contains all the functions and variables related to the nvhttp (GameStream) server.
 */
namespace nvhttp {

  /**
   * @brief The protocol version.
   * @details The version of the GameStream protocol we are mocking.
   * @note The negative 4th number indicates to Moonlight that this is Sunshine.
   */
  constexpr auto VERSION = "7.1.431.-1";

  /**
   * @brief The GFE version we are replicating.
   */
  constexpr auto GFE_VERSION = "3.23.0.74";

  /**
   * @brief The HTTP port, as a difference from the config port.
   */
  constexpr auto PORT_HTTP = 0;

  /**
   * @brief The HTTPS port, as a difference from the config port.
   */
  constexpr auto PORT_HTTPS = -5;

  /**
   * @brief Start the nvhttp server.
   * @examples
   * nvhttp::start();
   * @examples_end
   */
  // Registers what the app processes need
  void init_process();
  void start();

  void notify_remote_monitor_released(std::string_view client_uuid, std::uint64_t generation);
  void reconcile_remote_monitor_owners();
  // Conservative ownership observation for automatic display recovery. Call
  // under stream_lifecycle_mutex() so a fresh remote-role launch cannot enter
  // between this check and a guarded display mutation.
  bool has_remote_role_owner();

  /**
   * @brief Serialize shared stream start and final teardown.
   *
   * Acquire after the RTSP launch-request mutex, before protocol capture locks.
   * Starts hold it from their first idle-state observation through pending-owner
   * publication; final teardown holds it through its shared cleanup decision.
   */
  std::mutex &stream_lifecycle_mutex();

#ifdef _WIN32
  /** End all transports, pending launches and the app, then restore displays.
   * Revalidate the pinned local helper after draining in-flight starts.
   */
  void terminate_all_streams_from_host(const std::function<bool()> &authorized);
#endif

}  // namespace nvhttp
