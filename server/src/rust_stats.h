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
  void rust_host_stats_session_started();
  void rust_host_stats_session_ended();
  // Ends the paired clients' hardware metrics sampler
  void rust_hardware_metrics_stop();

  // list_sessions passes the RTSP sessions, {sessions}
  void rust_history_init(const char *path, rust_webui_query_t list_sessions);
  void rust_history_shutdown();

  struct rust_history_session_t {
    rust_str_t uuid;
    rust_str_t device_name;
    rust_str_t app_name;
    int width;
    int height;
    int target_fps;
    int encoder_bitrate_kbps;
    int requested_bitrate_kbps;
    rust_str_t codec;
    bool hdr;
    bool yuv444;
    int audio_channels;
    rust_str_t server_version;
    rust_str_t stream_gpu_model;
  };

  bool rust_history_is_available();
  void rust_history_begin_session(const rust_history_session_t *session);
  // An empty stream_gpu_model keeps the one from the start
  void rust_history_end_session(const char *uuid, const char *stream_gpu_model);
}
