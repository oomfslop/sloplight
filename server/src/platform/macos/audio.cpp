/**
 * @file src/platform/macos/audio.cpp
 * @brief The audio devices in front of the Rust audio capture.
 */
#include "src/config.h"
#include "src/logging.h"
#include "src/platform/common.h"
#include "src/rust_macos.h"

namespace platf {
  namespace {
    struct macos_mic_t: mic_t {
      util::safe_ptr<rust_macos_audio_t, rust_macos_audio_free> audio;

      capture_e sample(std::vector<float> &samples) override {
        return rust_macos_audio_read(audio.get(), samples.data(), samples.size()) ? capture_e::ok : capture_e::timeout;
      }
    };

    struct macos_audio_control_t: audio_control_t {
      int set_sink(const std::string &sink) override {
        BOOST_LOG(warning) << "audio_control_t::set_sink() unimplemented: "sv << sink;
        return 0;
      }

      std::unique_ptr<mic_t> microphone(const std::uint8_t *, int channels, std::uint32_t sample_rate, std::uint32_t frame_size, bool, bool host_audio_enabled) override {
        auto mic = std::make_unique<macos_mic_t>();
        mic->audio.reset(rust_macos_audio_open(config::audio.sink.c_str(), channels, sample_rate, frame_size, host_audio_enabled));
        return mic->audio ? std::move(mic) : nullptr;
      }

      bool is_sink_available(const std::string &sink) override {
        BOOST_LOG(warning) << "audio_control_t::is_sink_available() unimplemented: "sv << sink;
        return true;
      }

      std::optional<sink_t> sink_info() override {
        return sink_t {};
      }
    };
  }  // namespace

  std::unique_ptr<audio_control_t> audio_control() {
    return std::make_unique<macos_audio_control_t>();
  }
}  // namespace platf
