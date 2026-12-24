/**
 * @file src/audio.h
 * @brief Declarations for the C++ side of audio encoding.
 */
#pragma once

namespace audio {
  void init();

  /** @brief Check whether the linked FFmpeg build provides the AC-3 encoder. */
  bool ac3_available();
  /** @brief Check whether the linked FFmpeg build provides the E-AC-3 encoder. */
  bool eac3_available();
}  // namespace audio
