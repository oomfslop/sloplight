/**
 * @file src/rust_stream.h
 * @brief The streaming sessions of the server's Rust library.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Runs the RTSP server until shutdown, false if it can't start
  bool rust_rtsp_run();
  // Whether a launch is pending, or a session runs or tears down
  bool rust_stream_has_activity();
  // Ends the sessions and restores the shared state after the servers stopped
  void rust_stream_shut_down();
}
