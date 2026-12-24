/**
 * @file src/rust_audio.h
 * @brief C ABI of the audio code in crates/server.
 */
#pragma once

#include "rust.h"

extern "C" {
  struct rust_audio_config_t {
    int channels;
    int packet_duration;
    bool high_quality;
    bool host_audio;
    bool continuous;
    int custom_streams;  ///< 0 unless the client's surround params apply
    int custom_coupled_streams;
    std::uint8_t custom_mapping[8];
    int codec;  ///< 0 Opus, 1 AC-3, 2 E-AC-3
    int dolby_bitrate_kbps;
  };

  struct rust_audio_settings_t {
    bool stream;
    rust_str_t sink;
    rust_str_t virtual_sink;
    bool sink_capture_only;
    bool install_steam_drivers;
  };

  // Called on the audio threads
  struct rust_audio_platform_t {
    rust_audio_settings_t (*get_settings)();
    void (*raise_thread_priority)(bool critical);
    void *(*open_dolby)(bool eac3, std::int64_t bitrate, int channels);
    // Returns the packet length, or -1
    int (*encode_dolby)(void *encoder, const float *samples, std::size_t count, std::uint8_t *packet, std::size_t capacity);
    void (*free_dolby)(void *encoder);
#ifdef __APPLE__
    // microphone is a platf::mic_t
    void *(*open_microphone)(const std::uint8_t *mapping, int channels, std::uint32_t sample_rate, std::uint32_t frame_size, bool continuous, bool host_audio);
    // Returns a platf::capture_e and on success points samples at a frame valid until the next call
    int (*sample)(void *microphone, const float **samples);
    void (*free_microphone)(void *microphone);
#endif
  };

  void rust_audio_init(const rust_audio_platform_t *platform);
  // Encodes with the Dolby codec the client accepted, "AC3" or "EAC3", or Opus without one. Returns
  // the codec's name for the RTSP response.
  const char *rust_audio_configure_codec(rust_audio_config_t *config, rust_str_t accepted, bool high_quality);
  // Captures, encodes and sends the session's audio until wait_shutdown, which waits up to timeout_ms
  // (-1 for ever) for the session to shut down, returns true
  void rust_audio_capture(const rust_stream_session_t *session, const rust_audio_config_t *config, void *context, bool (*wait_shutdown)(void *context, std::int64_t timeout_ms));
#ifdef _WIN32
  // Moves the default off the virtual speakers an interrupted session left it on
  void rust_audio_recover();
  // Stops restoring the default devices in the background
  void rust_audio_stop_restore();
#endif
}
