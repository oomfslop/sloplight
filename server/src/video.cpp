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

#ifdef _WIN32
  #include "src/platform/windows/display.h"
  #include "src/platform/windows/display_vram.h"

extern "C" {
  #include <libavutil/hwcontext_d3d11va.h>
}
#endif

using namespace std::literals;

namespace video {
  void free_frame(AVFrame *frame) {
    av_frame_free(&frame);
  }

  void free_buffer(AVBufferRef *ref) {
    av_buffer_unref(&ref);
  }

#ifdef _WIN32
  SS_HDR_METADATA synthetic_probe_hdr_metadata() {
    SS_HDR_METADATA metadata {};
    metadata.displayPrimaries[0] = {35400, 14600};  // Rec.2020 red
    metadata.displayPrimaries[1] = {8500, 39850};  // Rec.2020 green
    metadata.displayPrimaries[2] = {6550, 2300};  // Rec.2020 blue
    metadata.whitePoint = {15635, 16450};  // D65
    metadata.maxDisplayLuminance = 1000;
    metadata.minDisplayLuminance = 1;
    metadata.maxContentLightLevel = 1000;
    metadata.maxFrameAverageLightLevel = 250;
    metadata.maxFullFrameLuminance = 400;
    return metadata;
  }

  void initialize_synthetic_display_geometry(platf::display_t &display, const config_t &config) {
    display.width = display.logical_width = display.env_width = display.env_logical_width = std::max(1, config.width);
    display.height = display.logical_height = display.env_height = display.env_logical_height = std::max(1, config.height);
  }

  // Encoder validation needs an initialized GPU and shareable surfaces, not a
  // desktop capture session. Bind D3D to the exact selected adapter so the
  // cache is owned by the device that actually created the probe surfaces.
  class synthetic_vram_display_t final: public platf::dxgi::display_vram_t {
  public:
    synthetic_vram_display_t(
      const config_t &config,
      const std::optional<platf::adapter_id_t> &required_adapter
    ):
        hdr_ {config.dynamicRange > 0 && !config.force_sdr} {
      initialize_synthetic_display_geometry(*this, config);
      width_before_rotation = width;
      height_before_rotation = height;
      capture_format = hdr_ ? DXGI_FORMAT_R16G16B16A16_FLOAT : DXGI_FORMAT_B8G8R8A8_UNORM;
      next_image_id.store(0, std::memory_order_relaxed);

      if (FAILED(CreateDXGIFactory1(IID_IDXGIFactory1, reinterpret_cast<void **>(&factory)))) {
        return;
      }

      for (UINT index = 0;; ++index) {
        IDXGIAdapter1 *candidate_ptr = nullptr;
        const auto status = factory->EnumAdapters1(index, &candidate_ptr);
        if (status == DXGI_ERROR_NOT_FOUND) {
          break;
        }
        if (FAILED(status) || !candidate_ptr) {
          return;
        }

        platf::dxgi::adapter_t candidate {candidate_ptr};
        DXGI_ADAPTER_DESC1 description {};
        if (FAILED(candidate->GetDesc1(&description)) ||
            (description.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0) {
          continue;
        }

        const platf::adapter_id_t candidate_id {
          .high_part = description.AdapterLuid.HighPart,
          .low_part = description.AdapterLuid.LowPart,
        };
        if (required_adapter && candidate_id != *required_adapter) {
          continue;
        }
        adapter = std::move(candidate);
        break;
      }

      if (!adapter) {
        return;
      }

      const D3D_FEATURE_LEVEL feature_levels[] {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
      if (FAILED(D3D11CreateDevice(
            adapter.get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
            platf::dxgi::D3D11_CREATE_DEVICE_FLAGS |
              D3D11_CREATE_DEVICE_BGRA_SUPPORT |
              D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            feature_levels, sizeof(feature_levels) / sizeof(D3D_FEATURE_LEVEL), D3D11_SDK_VERSION,
            &device, &feature_level, &device_ctx))) {
        device.reset();
        return;
      }

      // Query the initialized device rather than trusting the requested
      // adapter pointer. This is the identity published into the probe cache.
      platf::dxgi::dxgi_t dxgi;
      IDXGIAdapter *base_adapter = nullptr;
      IDXGIAdapter1 *actual_adapter = nullptr;
      if (FAILED(device->QueryInterface(IID_IDXGIDevice, reinterpret_cast<void **>(&dxgi))) ||
          FAILED(dxgi->GetAdapter(&base_adapter)) ||
          FAILED(base_adapter->QueryInterface(IID_IDXGIAdapter1, reinterpret_cast<void **>(&actual_adapter)))) {
        if (base_adapter) base_adapter->Release();
        device.reset();
        return;
      }
      base_adapter->Release();

      adapter.reset(actual_adapter);
      DXGI_ADAPTER_DESC1 actual_description {};
      if (FAILED(adapter->GetDesc1(&actual_description))) {
        device.reset();
        return;
      }
      captured_adapter_luid = actual_description.AdapterLuid;
      const platf::adapter_id_t actual_id {
        .high_part = captured_adapter_luid.HighPart,
        .low_part = captured_adapter_luid.LowPart,
      };
      if (required_adapter && actual_id != *required_adapter) {
        BOOST_LOG(error) << "Synthetic encoder probe initialized on a different adapter than requested.";
        device.reset();
      }
    }

    bool valid() const { return static_cast<bool>(device); }

    bool is_hdr() override { return hdr_; }

    bool get_hdr_metadata(SS_HDR_METADATA &metadata) override {
      if (!hdr_) {
        std::memset(&metadata, 0, sizeof(metadata));
        return false;
      }
      metadata = synthetic_probe_hdr_metadata();
      return true;
    }

    int dummy_img(platf::img_t *img_base) override {
      if (platf::dxgi::display_vram_t::dummy_img(img_base)) {
        return -1;
      }
      auto *img = static_cast<platf::dxgi::img_d3d_t *>(img_base);
      const float black[] = {0.0f, 0.0f, 0.0f, 0.0f};
      device_ctx->ClearRenderTargetView(img->capture_rt.get(), black);
      return 0;
    }

    platf::capture_e capture(
      const push_captured_image_cb_t &push,
      const pull_free_image_cb_t &pull,
      bool * /*cursor*/
    ) override {
      return capture_synthetic_black(push, pull, client_frame_rate);
    }

  protected:
    platf::capture_e snapshot(
      const pull_free_image_cb_t &,
      std::shared_ptr<platf::img_t> &,
      std::chrono::milliseconds,
      bool
    ) override { return platf::capture_e::error; }
    platf::capture_e release_snapshot() override { return platf::capture_e::ok; }

  private:
    bool hdr_;
  };

  // Software fallback still needs a fake source, but it must not reopen
  // Desktop Duplication merely to allocate a CPU image.
  class synthetic_ram_display_t final: public platf::dxgi::display_ram_t {
  public:
    synthetic_ram_display_t(
      const config_t &config,
      std::optional<platf::adapter_id_t> required_adapter
    ):
        adapter_id_ {std::move(required_adapter)},
        hdr_ {config.dynamicRange > 0 && !config.force_sdr} {
      initialize_synthetic_display_geometry(*this, config);
      capture_format = DXGI_FORMAT_B8G8R8A8_UNORM;
    }

    platf::capture_e capture(
      const push_captured_image_cb_t &,
      const pull_free_image_cb_t &,
      bool *
    ) override { return platf::capture_e::error; }

    std::optional<platf::adapter_id_t> capture_adapter_id() const override {
      return adapter_id_;
    }

    bool is_hdr() override { return hdr_; }

    bool get_hdr_metadata(SS_HDR_METADATA &metadata) override {
      if (!hdr_) {
        std::memset(&metadata, 0, sizeof(metadata));
        return false;
      }
      metadata = synthetic_probe_hdr_metadata();
      return true;
    }

  protected:
    platf::capture_e snapshot(
      const pull_free_image_cb_t &,
      std::shared_ptr<platf::img_t> &,
      std::chrono::milliseconds,
      bool
    ) override { return platf::capture_e::error; }
    platf::capture_e release_snapshot() override { return platf::capture_e::ok; }

  private:
    std::optional<platf::adapter_id_t> adapter_id_;
    bool hdr_;
  };

  std::shared_ptr<platf::display_t> make_synthetic_probe_display(
    const platf::mem_type_e type,
    const config_t &config,
    const std::optional<platf::adapter_id_t> &required_adapter
  ) {
    if (type == platf::mem_type_e::system) {
      return std::make_shared<synthetic_ram_display_t>(config, required_adapter);
    }

    auto display = std::make_shared<synthetic_vram_display_t>(config, required_adapter);
    if (!display->valid()) {
      return {};
    }
    return display;
  }

  // A protocol video stream is still required for Remote Input, but it must
  // never open a desktop/WGC/DD capture target. Reuse the synthetic D3D source
  // and feed black frames at the client cadence.
  std::shared_ptr<platf::display_t> make_black_display(const config_t &config) {
    auto display = std::make_shared<synthetic_vram_display_t>(config, std::nullopt);
    if (!display->valid()) return {};
    display->client_frame_rate = std::max(1, config.framerate);
    return display;
  }
#elif defined(__linux__) && defined(SUNSHINE_BUILD_CUDA)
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

#ifdef _WIN32
}

void do_nothing(void *) {
}

namespace video {
  util::Either<avcodec_buffer_t, int> dxgi_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *encode_device) {
    avcodec_buffer_t ctx_buf {av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA)};
    auto ctx = (AVD3D11VADeviceContext *) ((AVHWDeviceContext *) ctx_buf->data)->hwctx;

    std::fill_n((std::uint8_t *) ctx, sizeof(AVD3D11VADeviceContext), 0);

    auto device = (ID3D11Device *) encode_device->data;

    device->AddRef();
    ctx->device = device;

    ctx->lock_ctx = (void *) 1;
    ctx->lock = do_nothing;
    ctx->unlock = do_nothing;

    auto err = av_hwdevice_ctx_init(ctx_buf.get());
    if (err) {
      char err_str[AV_ERROR_MAX_STRING_SIZE] {0};
      BOOST_LOG(error) << "Failed to create FFMpeg hardware device context: "sv << av_make_error_string(err_str, AV_ERROR_MAX_STRING_SIZE, err);

      return err;
    }

    return ctx_buf;
  }
#endif
}  // namespace video
