/**
 * @file src/nvhttp.h
 * @brief Declarations for the nvhttp (GameStream) server.
 */
// macros
#pragma once

// standard includes
#include <functional>
#include <mutex>

/**
 * @brief Contains all the functions and variables related to the nvhttp (GameStream) server.
 */
namespace nvhttp {

  // Registers what the app processes need
  void init_process();
  // Runs the GameStream servers until shutdown
  void start();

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
