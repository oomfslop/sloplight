/**
 * @file src/audio.cpp
 * @brief Platform audio capture and FFmpeg Dolby encoding for the Rust audio pipeline.
 */
#include <algorithm>
#include <vector>

// Use the build's existing FFmpeg linkage for optional Dolby audio encoding.
extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/channel_layout.h>
#include <libavutil/frame.h>
}

// local includes
#include "audio.h"
#include "config.h"
#include "platform/common.h"
#include "process.h"

namespace audio {
  namespace {
    constexpr auto SAMPLE_RATE = 48000;

    /**
     * @brief Encode one interleaved stereo or 5.1 float PCM frame as an AC-3-family access unit.
     */
    class ffmpeg_audio_encoder_t {
    public:
      ffmpeg_audio_encoder_t() = default;
      ffmpeg_audio_encoder_t(const ffmpeg_audio_encoder_t &) = delete;
      ffmpeg_audio_encoder_t &operator=(const ffmpeg_audio_encoder_t &) = delete;
      ffmpeg_audio_encoder_t(ffmpeg_audio_encoder_t &&) = delete;
      ffmpeg_audio_encoder_t &operator=(ffmpeg_audio_encoder_t &&) = delete;

      ~ffmpeg_audio_encoder_t() {
        if (packet_) {
          av_packet_free(&packet_);
        }
        if (frame_) {
          av_frame_free(&frame_);
        }
        if (context_) {
          avcodec_free_context(&context_);
        }
      }

      /**
       * @brief Initialize the selected FFmpeg encoder for stereo or 5.1 PCM.
       *
       * @param codec_id FFmpeg codec identifier for AC-3 or E-AC-3.
       * @param bit_rate Target encoded bitrate in bits per second.
       * @param channels Number of channels; only 2 and 6 are supported.
       * @return True if the encoder context and frame buffers initialize successfully.
       */
      bool initialize(AVCodecID codec_id, std::int64_t bit_rate, int channels) {
        if (channels != 2 && channels != 6) {
          return false;
        }

        const auto *codec = avcodec_find_encoder(codec_id);
        if (!codec) {
          return false;
        }

        context_ = avcodec_alloc_context3(codec);
        if (!context_) {
          return false;
        }

        context_->bit_rate = bit_rate;
        context_->sample_rate = SAMPLE_RATE;
        context_->sample_fmt = AV_SAMPLE_FMT_FLTP;
        context_->time_base = AVRational {1, SAMPLE_RATE};
        context_->thread_count = 1;
        channels_ = channels;

        if (const auto channel_layout = channels == 2 ? AV_CH_LAYOUT_STEREO : AV_CH_LAYOUT_5POINT1_BACK; av_channel_layout_from_mask(&context_->ch_layout, channel_layout) < 0 || avcodec_open2(context_, codec, nullptr) < 0) {
          return false;
        }

        // AC-3 and E-AC-3 use 1536 samples per frame here (32 ms at 48 kHz).
        if (context_->frame_size != 1536) {
          return false;
        }

        frame_ = av_frame_alloc();
        if (!frame_) {
          return false;
        }

        frame_->format = context_->sample_fmt;
        frame_->sample_rate = context_->sample_rate;
        frame_->nb_samples = context_->frame_size;
        if (av_channel_layout_copy(&frame_->ch_layout, &context_->ch_layout) < 0 || av_frame_get_buffer(frame_, 0) < 0) {
          return false;
        }

        packet_ = av_packet_alloc();
        return packet_ != nullptr;
      }

      /**
       * @brief Encode an interleaved floating-point PCM frame into a Dolby access unit.
       * @return Encoded access-unit size in bytes, or -1 if input validation or encoding fails.
       */
      int encode(const float *interleaved, std::size_t count, std::uint8_t *output, std::size_t capacity) {
        if (!frame_ || count != static_cast<std::size_t>(frame_->nb_samples * channels_)) {
          return -1;
        }

        if (av_frame_make_writable(frame_) < 0) {
          return -1;
        }

        for (int channel = 0; channel < channels_; ++channel) {
          auto *destination = static_cast<float *>(static_cast<void *>(frame_->extended_data[channel]));
          for (int sample = 0; sample < frame_->nb_samples; ++sample) {
            destination[sample] = interleaved[static_cast<std::size_t>(sample * channels_ + channel)];
          }
        }

        frame_->pts = next_pts_;
        next_pts_ += frame_->nb_samples;

        if (avcodec_send_frame(context_, frame_) < 0 || avcodec_receive_packet(context_, packet_) < 0) {
          av_packet_unref(packet_);
          return -1;
        }

        const auto packet_size = packet_->size;
        if (packet_size <= 0 || static_cast<std::size_t>(packet_size) > capacity) {
          av_packet_unref(packet_);
          return -1;
        }

        std::copy_n(packet_->data, packet_size, output);
        av_packet_unref(packet_);
        return packet_size;
      }

    private:
      AVCodecContext *context_ {nullptr};
      AVFrame *frame_ {nullptr};
      AVPacket *packet_ {nullptr};
      std::int64_t next_pts_ {0};
      int channels_ {0};
    };

    struct microphone_t {
      std::unique_ptr<platf::mic_t> mic;
      std::vector<float> samples;
    };

    platf::audio_control_t &to_control(void *control) {
      return *static_cast<platf::audio_control_t *>(control);
    }

    const rust_audio_platform_t platform {
      .create_control = []() -> void * {
        return platf::audio_control().release();
      },
      .free_control = [](void *control) {
        delete &to_control(control);
      },
      .sink_info = [](void *control, void *context, void (*add)(void *context, rust_str_t sink)) {
        const auto sink = to_control(control).sink_info();
        if (!sink) {
          return false;
        }
        add(context, {sink->host.data(), sink->host.size()});
        if (sink->null) {
          for (const auto *name : {&sink->null->stereo, &sink->null->surround51, &sink->null->surround71}) {
            add(context, {name->data(), name->size()});
          }
        }
        return true;
      },
      .set_sink = [](void *control, rust_str_t sink, bool capture_only) {
        const std::string name {sink.data, sink.length};
        return capture_only ? to_control(control).set_capture_sink(name) : to_control(control).set_sink(name);
      },
      .restore_sink = [](void *control, rust_str_t sink) {
        const std::string name {sink.data, sink.length};
        if (!name.empty()) {
          to_control(control).restore_sink(name);
        }
        to_control(control).reset_default_device(name);
      },
      .open_microphone = [](void *control, const std::uint8_t *mapping, int channels, std::uint32_t sample_rate, std::uint32_t frame_size, bool continuous, bool host_audio) -> void * {
        auto mic = to_control(control).microphone(mapping, channels, sample_rate, frame_size, continuous, host_audio);
        return mic ? new microphone_t {std::move(mic), std::vector<float>(frame_size * channels)} : nullptr;
      },
      .sample = [](void *microphone, const float **samples) {
        auto &m = *static_cast<microphone_t *>(microphone);
        *samples = m.samples.data();
        return static_cast<int>(m.mic->sample(m.samples));
      },
      .free_microphone = [](void *microphone) {
        delete static_cast<microphone_t *>(microphone);
      },
      .app_active = [] {
        return proc::proc.current_app_id() > 0;
      },
      .raise_thread_priority = [](bool critical) {
        platf::adjust_thread_priority(critical ? platf::thread_priority_e::critical : platf::thread_priority_e::high);
      },
      .open_dolby = [](bool eac3, std::int64_t bitrate, int channels) -> void * {
        auto encoder = std::make_unique<ffmpeg_audio_encoder_t>();
        return encoder->initialize(eac3 ? AV_CODEC_ID_EAC3 : AV_CODEC_ID_AC3, bitrate, channels) ? encoder.release() : nullptr;
      },
      .encode_dolby = [](void *encoder, const float *samples, std::size_t count, std::uint8_t *packet, std::size_t capacity) {
        return static_cast<ffmpeg_audio_encoder_t *>(encoder)->encode(samples, count, packet, capacity);
      },
      .free_dolby = [](void *encoder) {
        delete static_cast<ffmpeg_audio_encoder_t *>(encoder);
      },
    };

    int dolby_bitrate_kbps(bool eac3, bool high_quality, int channels) {
      if (channels == 2) return high_quality ? 192 : 128;
      if (channels == 6) {
        if (eac3) return high_quality ? 384 : 192;
        return high_quality ? 640 : 384;
      }
      return 0;
    }
  }  // namespace

  void init() {
    rust_audio_init(&platform);
  }

  std::shared_ptr<void> capture_before_display_change() {
#ifdef _WIN32
    if (config::audio.stream) {
      if (auto hold = rust_audio_hold()) {
        return {hold, rust_audio_release};
      }
    }
#endif
    return {};
  }

  bool ac3_available() {
    return avcodec_find_encoder(AV_CODEC_ID_AC3) != nullptr;
  }

  bool eac3_available() {
    return avcodec_find_encoder(AV_CODEC_ID_EAC3) != nullptr;
  }

  dolby_codec_e configure_dolby_audio(
    rust_audio_config_t &config,
    std::string_view offered,
    std::string_view accepted,
    bool ac3_encoder_available,
    bool eac3_encoder_available,
    bool high_quality
  ) {
    using enum audio::dolby_codec_e;
    const bool supported_channels = config.channels == 2 || config.channels == 6;
    auto selected = opus;
    if (supported_channels && offered == "AC3" && accepted == offered && ac3_encoder_available) {
      selected = ac3;
    } else if (supported_channels && offered == "EAC3" && accepted == offered && eac3_encoder_available) {
      selected = eac3;
    }
    config.codec = static_cast<int>(selected);
    config.dolby_bitrate_kbps = 0;
    if (selected != opus) {
      config.packet_duration = 32;
      config.high_quality = true;
      config.custom_streams = 0;
      config.dolby_bitrate_kbps = dolby_bitrate_kbps(selected == eac3, high_quality, config.channels);
    }
    return selected;
  }

  std::string_view dolby_codec_name(dolby_codec_e codec) {
    using enum audio::dolby_codec_e;
    switch (codec) {
      case ac3: return "AC3";
      case eac3: return "EAC3";
      case opus:
      default: return "Opus";
    }
  }
}  // namespace audio
