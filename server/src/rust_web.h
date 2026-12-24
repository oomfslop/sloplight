/**
 * @file src/rust_web.h
 * @brief The web UI, GameStream server, pairing and tray parts of the server's Rust library.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Runs an offline recovery command of the process's command line and returns its exit code, -1 for
  // any other command line
  int rust_recovery_run();
}
