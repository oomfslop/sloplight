/**
 * @file src/rust_audio.h
 * @brief C ABI of the audio code in crates/server.
 */
#pragma once

#include "rust.h"

extern "C" {
#ifdef _WIN32
  // Moves the default off the virtual speakers an interrupted session left it on
  void rust_audio_recover();
  // Stops restoring the default devices in the background
  void rust_audio_stop_restore();
#endif
}
