/**
 * @file src/audio.h
 * @brief Declarations for the platform side of audio capture and encoding.
 */
#pragma once

#include "audio_display_transition.h"
#include "rust.h"

#include <memory>
#include <string_view>

namespace audio {
  void init();

  /**
   * @brief Hold the shared audio snapshot before Windows display changes.
   * @note Transfer the hold from pending launch to capture; display-recovery
   *       snapshots must not retain it after capture ends. This does not route
   *       audio or publish a capture owner, and returns empty on other platforms.
   */
  std::shared_ptr<void> capture_before_display_change();

  /** @brief Check whether the linked FFmpeg build provides the AC-3 encoder. */
  bool ac3_available();
  /** @brief Check whether the linked FFmpeg build provides the E-AC-3 encoder. */
  bool eac3_available();

  enum class dolby_codec_e { opus, ac3, eac3 };

  /** @brief Configure Dolby only after an exact offer/accept match; otherwise retain Opus. */
  dolby_codec_e configure_dolby_audio(
    rust_audio_config_t &config,
    std::string_view offered,
    std::string_view accepted,
    bool ac3_encoder_available,
    bool eac3_encoder_available,
    bool high_quality
  );

  /** @brief Return the encoded format's RTSP response-header label. */
  std::string_view dolby_codec_name(dolby_codec_e codec);
}  // namespace audio
