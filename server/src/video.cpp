/**
 * @file src/video.cpp
 * @brief The video streams of a session, and what the encoders still in C++ need.
 */
#include "video.h"

#include "globals.h"
#include "input.h"
#include "logging.h"
#include "platform/common.h"
#include "rust.h"
#include "rust_video.h"

#include <chrono>
#include <cstring>
#include <tuple>

#if defined(__linux__) && defined(SUNSHINE_BUILD_CUDA)
  #include "platform/linux/cuda.h"
#endif

using namespace std::literals;

namespace video {
  void free_frame(AVFrame *frame) {
    av_frame_free(&frame);
  }

  void free_buffer(AVBufferRef *ref) {
    av_buffer_unref(&ref);
  }

#if defined(__linux__) && defined(SUNSHINE_BUILD_CUDA)
  std::shared_ptr<platf::display_t> make_black_display(const config_t &config) {
    return ::cuda::make_black_display(config);
  }
#else
  std::shared_ptr<platf::display_t> make_black_display(const config_t &) {
    return {};
  }
#endif

  namespace {
    using clock = std::chrono::steady_clock;

    struct client_t {
      safe::mail_raw_t::event_t<bool> shutdown;
      safe::mail_raw_t::event_t<bool> idr;
      safe::mail_raw_t::event_t<std::pair<std::int64_t, std::int64_t>> invalidation;
      safe::mail_raw_t::event_t<int> bitrate;
      safe::mail_raw_t::event_t<std::pair<int, int>> size;
      safe::mail_raw_t::event_t<hdr_info_t> hdr;
      safe::mail_raw_t::event_t<input::touch_port_t> touch_port;
      safe::mail_raw_t::queue_t<packet_t> packets;
      std::function<bool()> target_valid;
      void *channel_data;
    };

    client_t &to_client(void *context) {
      return *static_cast<client_t *>(context);
    }

    template<class T>
    bool take_last(const safe::mail_raw_t::event_t<T> &event, T &value) {
      bool taken = false;
      while (event->peek()) {
        if (auto next = event->pop(0ms)) {
          value = std::move(*next);
          taken = true;
        }
      }
      return taken;
    }

    std::string_view to_view(const rust_str_t &text) {
      return {reinterpret_cast<const char *>(text.data), text.length};
    }

    std::optional<clock::time_point> to_time(clock::time_point now, std::int64_t age) {
      return age < 0 ? std::nullopt : std::optional {now - std::chrono::nanoseconds {age}};
    }

    struct packet_raw_rust: packet_raw_t {
      explicit packet_raw_rust(const rust_video_packet_t &packet):
          packet {packet} {
        const auto now = clock::now();
        after_ref_frame_invalidation = packet.after_invalidation;
        pyrowave_critical_bytes = packet.critical_bytes;
        pyrowave_detail_fec_percentage = packet.detail_fec_percentage;
        pyrowave_frame_wire_budget = packet.wire_budget;
        frame_timestamp = to_time(now, packet.captured_ns);
        host_processing_timestamp = to_time(now, packet.processed_ns);
        rust_video_get_replacements(packet.handle, &header_replacements, [](void *context, const rust_video_replacement_t *replacement) {
          static_cast<std::vector<replace_t> *>(context)->emplace_back(to_view(replacement->old), to_view(replacement->replacement));
        });
        replacements = &header_replacements;
      }

      packet_raw_rust(const packet_raw_rust &) = delete;

      ~packet_raw_rust() override {
        rust_video_free_packet(packet.handle);
      }

      bool is_idr() override {
        return packet.idr;
      }

      int64_t frame_index() override {
        return packet.frame;
      }

      uint8_t *data() override {
        return const_cast<uint8_t *>(packet.data);
      }

      size_t data_size() override {
        return packet.length;
      }

      rust_video_packet_t packet;
      std::vector<replace_t> header_replacements;
    };

    const rust_video_client_t client_callbacks {
      .is_shut_down = [](void *context) {
        return to_client(context).shutdown->peek();
      },
      .shut_down = [](void *context) {
        to_client(context).shutdown->raise(true);
      },
      .is_target_valid = [](void *context) {
        const auto &is_valid = to_client(context).target_valid;
        return !is_valid || is_valid();
      },
      .take_idr_request = [](void *context) {
        const auto &idr = to_client(context).idr;
        return idr->peek() && idr->pop();
      },
      .take_invalidation = [](void *context, std::int64_t *first, std::int64_t *last) {
        std::pair<std::int64_t, std::int64_t> frames;
        if (!take_last(to_client(context).invalidation, frames)) {
          return false;
        }
        std::tie(*first, *last) = frames;
        return true;
      },
      .take_bitrate = [](void *context, int *kbps) {
        return take_last(to_client(context).bitrate, *kbps);
      },
      .take_size = [](void *context, int *width, int *height) {
        std::pair<int, int> size;
        if (!take_last(to_client(context).size, size)) {
          return false;
        }
        std::tie(*width, *height) = size;
        return true;
      },
      .set_hdr_mode = [](void *context, const void *metadata) {
        auto info = std::make_unique<hdr_info_raw_t>(metadata != nullptr);
        if (metadata) {
          std::memcpy(&info->metadata, metadata, sizeof(info->metadata));
        }
        to_client(context).hdr->raise(std::move(info));
      },
      .publish_touch_port = [](void *context, const rust_video_touch_port_t *port) {
        input::touch_port_t result {
          {port->offset_x, port->offset_y, port->width, port->height, 0, 0, std::string {to_view(port->output)}},
          port->env_width,
          port->env_height,
          port->client_offset_x,
          port->client_offset_y,
          port->inverse_scale,
          port->logical_scale,
          port->env_logical_width,
          port->env_logical_height,
          port->generation,
          port->sequence,
          port->valid,
        };
        to_client(context).touch_port->raise(std::move(result));
      },
      .send = [](void *context, const rust_video_packet_t *raw, bool replaces_pending) {
        auto &client = to_client(context);
        packet_t packet = std::make_unique<packet_raw_rust>(*raw);
        packet->channel_data = client.channel_data;
        if (replaces_pending) {
          // Other sessions' packets stay
          client.packets->raise_latest(std::move(packet), [channel_data = client.channel_data](const packet_t &pending) {
            return pending->channel_data == channel_data;
          });
        } else {
          client.packets->raise(std::move(packet));
        }
      },
      .free = [](void *context) {
        delete static_cast<client_t *>(context);
      },
    };
  }  // namespace

  void capture(
    safe::mail_t mail,
    config_t config,
    void *channel_data
  ) {
    const rust_video_request_t request {
      .stream = {
        .width = config.width,
        .height = config.height,
        .framerate = config.framerate,
        .framerate_x100 = config.framerateX100,
        .bitrate_kbps = config.bitrate,
        .slices_per_frame = config.slicesPerFrame,
        .reference_frames = config.numRefFrames,
        .video_format = config.videoFormat,
        .ten_bit = config.dynamicRange != 0,
        .yuv444 = config.chromaSamplingType == 1,
        .force_sdr = config.force_sdr,
        .prefer_ten_bit_sdr = config.prefer_sdr_10bit,
        .rtx_hdr = config.rtx_hdr_active,
        .intra_refresh = config.enableIntraRefresh != 0,
        .vrr_low_latency = config.vrr_low_latency,
        .efficient = config.efficient,
        .needs_stable_images = config.shared_capture_pyrowave,
        .desk_client = {config.desk_client.data(), config.desk_client.size()},
      },
      .source = static_cast<int>(config.capture_source),
      .has_output = config.capture_output.has_value(),
      .output = config.capture_output ? rust_str_t {config.capture_output->data(), config.capture_output->size()} : rust_str_t {},
      .csc_mode = config.encoderCscMode,
      .encoding_framerate = config.encodingFramerate,
      .client_bitrate_kbps = config.client_requested_bitrate,
      .rtx_hdr_peak_nits = config.rtx_hdr_peak_nits,
      .hide_cursor = config.hide_cursor,
      .quiet_idle = config.quiet_idle,
      .packet_size = config.packetsize,
      .length_prefixed = config.pyrowave_framing == pyrowave::policy::framing_e::length_prefixed,
      .min_parity_shards = config.pyrowave_min_parity_shards,
    };
    auto client = std::make_unique<client_t>(
      mail->event<bool>(mail::shutdown),
      mail->event<bool>(mail::idr),
      mail->event<std::pair<std::int64_t, std::int64_t>>(mail::invalidate_ref_frames),
      mail->event<int>(mail::dynamic_bitrate),
      mail->event<std::pair<int, int>>(mail::desk_resize),
      mail->event<hdr_info_t>(mail::hdr),
      mail->event<input::touch_port_t>(mail::touch_port),
      mail::man->queue<packet_t>(mail::video_packets),
      config.capture_target_valid,
      channel_data
    );
    rust_video_run(client.release(), &client_callbacks, &request);
  }

#ifndef _WIN32
  // Linux only declaration
  typedef int (*vaapi_init_avcodec_hardware_input_buffer_fn)(platf::avcodec_encode_device_t *encode_device, AVBufferRef **hw_device_buf);

  util::Either<avcodec_buffer_t, int> vaapi_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *encode_device) {
    avcodec_buffer_t hw_device_buf;

    // If an egl hwdevice
    if (encode_device->data) {
      if (((vaapi_init_avcodec_hardware_input_buffer_fn) encode_device->data)(encode_device, &hw_device_buf)) {
        return -1;
      }

      return hw_device_buf;
    }

    auto render_device = config::video.adapter_name.empty() ? nullptr : config::video.adapter_name.c_str();

    auto status = av_hwdevice_ctx_create(&hw_device_buf, AV_HWDEVICE_TYPE_VAAPI, render_device, nullptr, 0);
    if (status < 0) {
      char string[AV_ERROR_MAX_STRING_SIZE];
      BOOST_LOG(error) << "Failed to create a VAAPI device: "sv << av_make_error_string(string, AV_ERROR_MAX_STRING_SIZE, status);
      return -1;
    }

    return hw_device_buf;
  }

#ifdef SUNSHINE_BUILD_VULKAN
  typedef int (*vulkan_init_avcodec_hardware_input_buffer_fn)(platf::avcodec_encode_device_t *encode_device, AVBufferRef **hw_device_buf);

  util::Either<avcodec_buffer_t, int> vulkan_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *encode_device) {
    avcodec_buffer_t hw_device_buf;

    if (encode_device && encode_device->data) {
      if (((vulkan_init_avcodec_hardware_input_buffer_fn) encode_device->data)(encode_device, &hw_device_buf)) {
        return -1;
      }
      return hw_device_buf;
    }

    auto render_device = config::video.adapter_name.empty() ? nullptr : config::video.adapter_name.c_str();
    auto status = av_hwdevice_ctx_create(&hw_device_buf, AV_HWDEVICE_TYPE_VULKAN, render_device, nullptr, 0);
    if (status < 0) {
      char string[AV_ERROR_MAX_STRING_SIZE];
      BOOST_LOG(error) << "Failed to create a Vulkan device: "sv << av_make_error_string(string, AV_ERROR_MAX_STRING_SIZE, status);
      return -1;
    }

    return hw_device_buf;
  }
#endif

  util::Either<avcodec_buffer_t, int> cuda_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *encode_device) {
    avcodec_buffer_t hw_device_buf;

    auto status = av_hwdevice_ctx_create(&hw_device_buf, AV_HWDEVICE_TYPE_CUDA, nullptr, nullptr, 1 /* AV_CUDA_USE_PRIMARY_CONTEXT */);
    if (status < 0) {
      char string[AV_ERROR_MAX_STRING_SIZE];
      BOOST_LOG(error) << "Failed to create a CUDA device: "sv << av_make_error_string(string, AV_ERROR_MAX_STRING_SIZE, status);
      return -1;
    }

    return hw_device_buf;
  }

  util::Either<avcodec_buffer_t, int> vt_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *encode_device) {
    avcodec_buffer_t hw_device_buf;

    auto status = av_hwdevice_ctx_create(&hw_device_buf, AV_HWDEVICE_TYPE_VIDEOTOOLBOX, nullptr, nullptr, 0);
    if (status < 0) {
      char string[AV_ERROR_MAX_STRING_SIZE];
      BOOST_LOG(error) << "Failed to create a VideoToolbox device: "sv << av_make_error_string(string, AV_ERROR_MAX_STRING_SIZE, status);
      return -1;
    }

    return hw_device_buf;
  }
#endif
}  // namespace video
