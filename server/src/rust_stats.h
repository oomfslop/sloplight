/**
 * @file src/rust_stats.h
 * @brief Declarations for the Rust log, host statistics and session history.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Severities are 0 verbose, 1 debug, 2 info, 3 warning, 4 error and 5 fatal.
  // Until rust_log_init and after rust_log_stop records go to stdout only.
  void rust_log_init(int min_log_level, const char *log_file);
  void rust_log_stop();
  void rust_log_flush();
  bool rust_log_is_enabled(int severity);
  void rust_log_write(int severity, const char *text, std::size_t length);

  // Starts the sampler, which reads counters only while something streams or the web UI asks
  void rust_host_stats_start();
  void rust_host_stats_stop();
  // Ends the paired clients' hardware metrics sampler
  void rust_hardware_metrics_stop();

  void rust_history_init(const char *path);
  void rust_history_shutdown();
}
