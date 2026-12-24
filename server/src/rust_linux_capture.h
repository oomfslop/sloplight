/**
 * @file src/rust_linux_capture.h
 * @brief Declarations for the Linux screen capture written in Rust.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Runs a maintenance command of the package and returns its exit code, -1 for other arguments
  int rust_linux_run_maintenance(int argc, char **argv);
  void rust_linux_print_maintenance_help();
  // False if the process may not go on
  bool rust_linux_sanitize_capabilities();
  // Whether a managed virtual display is captured
  bool rust_linux_capture_is_managed();
}
