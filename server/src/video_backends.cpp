/**
 * @file src/video_backends.cpp
 * @brief Hands the capture and encode backends still in C++ to crates/server.
 */
#include "display_device.h"
#include "nvenc/nvenc_encoder.h"
#include "platform/common.h"
#include "pyrowave_host.h"
#include "rust_video.h"
#include "video.h"

#include <typeinfo>

#ifdef _WIN32
  #include "amf/amf_d3d11.h"
  #include "platform/windows/display_vram.h"
  #include "platform/windows/misc.h"
  #include "platform/windows/virtual_display.h"
#endif
#ifdef __linux__
  #include "platform/linux/rtx_hdr_runtime.h"
#endif
#if defined(__linux__) && defined(SUNSHINE_BUILD_CUDA)
  #include "platform/linux/cuda.h"
#endif

using namespace std::literals;

struct rust_video_display_t {
  std::shared_ptr<platf::display_t> display;
  platf::mem_type_e mem_type;
};

struct rust_video_image_t {
  std::shared_ptr<platf::img_t> image;
};

struct rust_video_converter_t {
  std::unique_ptr<platf::encode_device_t> device;
  platf::mem_type_e mem_type;
  video::config_t config;
  std::weak_ptr<platf::display_t> display;

  platf::avcodec_encode_device_t &avcodec() {
    return static_cast<platf::avcodec_encode_device_t &>(*device);
  }

  // The devices that can do without the display keep it only while they convert
  std::shared_ptr<platf::display_t> release_display() {
    if (auto *amf = dynamic_cast<platf::amf_encode_device_t *>(device.get())) {
      return amf->release_display_lease_for_initialization();
    }
    if (auto *avcodec = dynamic_cast<platf::avcodec_encode_device_t *>(device.get())) {
      return avcodec->release_display_lease_for_initialization();
    }
    return nullptr;
  }

  void restore_display() {
    if (auto *amf = dynamic_cast<platf::amf_encode_device_t *>(device.get())) {
      amf->restore_display_lease_after_initialization(display.lock());
    } else if (auto *avcodec = dynamic_cast<platf::avcodec_encode_device_t *>(device.get())) {
      avcodec->restore_display_lease_after_initialization(display.lock());
    }
  }
};

struct rust_video_pyrowave_t {
  std::unique_ptr<pyrowave::host::encoder_t> encoder;
  std::vector<std::uint8_t> frame;
};

namespace video {
#ifdef _WIN32
  std::shared_ptr<platf::display_t> make_synthetic_probe_display(platf::mem_type_e type, const config_t &config, const std::optional<platf::adapter_id_t> &required_adapter);
  util::Either<avcodec_buffer_t, int> dxgi_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *);
#endif
  std::shared_ptr<platf::display_t> make_black_display(const config_t &config);
  util::Either<avcodec_buffer_t, int> vaapi_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *);
  util::Either<avcodec_buffer_t, int> cuda_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *);
  util::Either<avcodec_buffer_t, int> vt_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *);
#ifdef SUNSHINE_BUILD_VULKAN
  util::Either<avcodec_buffer_t, int> vulkan_init_avcodec_hardware_input_buffer(platf::avcodec_encode_device_t *);
#endif

  namespace {
    using clock = std::chrono::steady_clock;

    config_t to_config(const rust_video_config_t &raw) {
      config_t config {};
      config.width = raw.width;
      config.height = raw.height;
      config.framerate = raw.framerate;
      config.framerateX100 = raw.framerate_x100;
      config.bitrate = raw.bitrate_kbps;
      config.slicesPerFrame = raw.slices_per_frame;
      config.numRefFrames = raw.reference_frames;
      config.videoFormat = raw.video_format;
      config.dynamicRange = raw.ten_bit;
      config.chromaSamplingType = raw.yuv444;
      config.force_sdr = raw.force_sdr;
      config.prefer_sdr_10bit = raw.prefer_ten_bit_sdr;
      config.rtx_hdr_active = raw.rtx_hdr;
      config.enableIntraRefresh = raw.intra_refresh;
      config.vrr_low_latency = raw.vrr_low_latency;
      config.efficient = raw.efficient;
      config.shared_capture_pyrowave = raw.needs_stable_images;
      config.desk_client.assign(raw.desk_client.data, raw.desk_client.length);
      return config;
    }

    sunshine_colorspace_t to_colorspace(const rust_video_color_t &color) {
      return {static_cast<colorspace_e>(color.colorspace), color.full_range, color.bit_depth};
    }

    std::optional<platf::adapter_id_t> to_adapter(const rust_video_adapter_t *adapter) {
      if (!adapter) {
        return std::nullopt;
      }
      return platf::adapter_id_t {adapter->high, adapter->low};
    }

    std::int64_t get_age(const std::optional<clock::time_point> &time) {
      return time ? std::max<std::int64_t>(0, std::chrono::nanoseconds {clock::now() - *time}.count()) : -1;
    }

    rust_video_display_t *wrap_display(std::shared_ptr<platf::display_t> display, platf::mem_type_e mem_type) {
      return display ? new rust_video_display_t {std::move(display), mem_type} : nullptr;
    }

    rust_video_converter_t *wrap_device(const rust_video_display_t &display, std::unique_ptr<platf::encode_device_t> device, const rust_video_encode_params_t &params) {
      if (!device) {
        return nullptr;
      }
      auto config = to_config(params.config);
      if (config.rtx_hdr_active && !device->supports_rtx_hdr()) {
        BOOST_LOG(error) << "RTX HDR requires an SDR capture source and a CUDA/GL NVIDIA encoder on Linux.";
        return nullptr;
      }
      device->colorspace = to_colorspace(params.color);
      device->rtx_hdr_active = config.rtx_hdr_active;
      if (params.hdr_metadata) {
        std::memcpy(&device->hdr_metadata, params.hdr_metadata, sizeof(device->hdr_metadata));
        device->hdr_metadata_valid = true;
      }
      auto converter = std::make_unique<rust_video_converter_t>(std::move(device), display.mem_type, std::move(config), display.display);
      converter->release_display();
      return converter.release();
    }

    void get_display_names(int mem_type, void *context, rust_write_bytes_t write) {
      for (const auto &name : platf::display_names(static_cast<platf::mem_type_e>(mem_type))) {
        write(context, reinterpret_cast<const std::uint8_t *>(name.data()), name.size());
      }
    }

    rust_video_display_t *open_display(int mem_type, rust_str_t name, const rust_video_config_t *config, const rust_video_adapter_t *adapter, bool pad_output) {
      const auto type = static_cast<platf::mem_type_e>(mem_type);
      auto display = platf::display(type, {name.data, name.length}, to_config(*config), to_adapter(adapter));
      if (display && pad_output) {
        display->pad_output = true;
      }
      return wrap_display(std::move(display), type);
    }

    rust_video_display_t *open_synthetic_display(int mem_type, const rust_video_config_t *config, const rust_video_adapter_t *adapter, bool black) {
      const auto type = static_cast<platf::mem_type_e>(mem_type);
      if (black) {
        return wrap_display(make_black_display(to_config(*config)), type);
      }
#ifdef _WIN32
      return wrap_display(make_synthetic_probe_display(type, to_config(*config), to_adapter(adapter)), type);
#elif defined(__linux__) && defined(SUNSHINE_BUILD_CUDA)
      return wrap_display(::cuda::make_nvenc_probe_display(to_config(*config)), type);
#else
      return nullptr;
#endif
    }

    void get_geometry(const rust_video_display_t *self, rust_video_geometry_t *geometry) {
      const auto &display = *self->display;
      *geometry = {
        display.offset_x,
        display.offset_y,
        display.env_width,
        display.env_height,
        display.env_logical_width,
        display.env_logical_height,
        display.width,
        display.height,
        display.logical_width,
        display.logical_height,
      };
    }

    bool get_input_geometry(const rust_video_display_t *self, rust_video_input_geometry_t *geometry) {
      const auto snapshot = self->display->input_geometry_snapshot();
      if (!snapshot) {
        return false;
      }
      *geometry = {
        snapshot->capture_generation,
        snapshot->geometry_sequence,
        snapshot->valid,
        snapshot->offset_x,
        snapshot->offset_y,
        snapshot->desktop_width,
        snapshot->desktop_height,
      };
      return true;
    }

    bool get_refresh_rate(const rust_video_display_t *self, int *numerator, int *denominator) {
#ifdef _WIN32
      if (const auto *display = dynamic_cast<const platf::dxgi::display_base_t *>(self->display.get())) {
        *numerator = static_cast<int>(display->display_refresh_rate.Numerator);
        *denominator = static_cast<int>(display->display_refresh_rate.Denominator);
        return true;
      }
#endif
      return false;
    }

    int capture(rust_video_display_t *self, const rust_video_sink_t *sink) {
      bool cursor = sink->has_cursor(sink->context);
      const auto push = [&](std::shared_ptr<platf::img_t> &&image, bool frame_captured) {
        bool goes_on;
        if (frame_captured && image) {
          const rust_video_timestamps_t timestamps {get_age(image->frame_timestamp), get_age(image->host_processing_timestamp)};
          bool placeholder = false;
#ifdef _WIN32
          if (const auto *d3d_image = dynamic_cast<const platf::dxgi::img_d3d_t *>(image.get())) {
            placeholder = d3d_image->dummy;
          }
#endif
          goes_on = sink->push(sink->context, image.get(), &timestamps, placeholder);
        } else {
          goes_on = sink->report_idle(sink->context);
        }
        cursor = sink->has_cursor(sink->context);
        return goes_on;
      };
      const auto pull = [&](std::shared_ptr<platf::img_t> &image) {
        image.reset();
        const auto *free = sink->pull(sink->context);
        if (!free) {
          return false;
        }
        image = free->image;
        image->frame_timestamp.reset();
        image->host_processing_timestamp.reset();
        image->capture_pacing_timestamp.reset();
        return true;
      };
      return static_cast<int>(self->display->capture(push, pull, &cursor));
    }

    void request_stop([[maybe_unused]] rust_video_display_t *self) {
#ifdef _WIN32
      if (auto *display = dynamic_cast<platf::dxgi::display_base_t *>(self->display.get())) {
        display->request_capture_stop();
      }
#endif
    }

    rust_video_image_t *create_image(rust_video_display_t *self, rust_video_image_info_t *info) {
      auto image = self->display->alloc_img();
      if (!image) {
        return nullptr;
      }
      *info = {image.get(), false};
#ifdef _WIN32
      info->shared_with_devices = dynamic_cast<platf::dxgi::img_d3d_t *>(image.get());
#endif
      return new rust_video_image_t {std::move(image)};
    }

    rust_video_converter_t *create_avcodec(rust_video_display_t *self, const rust_video_encode_params_t *params, bool *in_memory) {
      const auto pix_fmt = static_cast<platf::pix_fmt_e>(params->pix_fmt);
      auto device = self->display->make_deferred_avcodec_encode_device(pix_fmt);
      if (!device) {
        device = self->display->make_avcodec_encode_device(pix_fmt);
      }
      auto *converter = wrap_device(*self, std::move(device), *params);
      if (converter) {
        const auto &created = *converter->device;
        *in_memory = typeid(created) == typeid(platf::avcodec_encode_device_t);
        if (*in_memory) {
          delete converter;
          converter = nullptr;
        }
      }
      return converter;
    }

    int initialize(rust_video_converter_t *self) {
      using enum amf::lifecycle::initialization_failure_e;
      auto &device = *self->device;
      if (auto *nvenc = dynamic_cast<platf::nvenc_encode_device_t *>(&device)) {
        return static_cast<int>(nvenc->init_encoder(self->config, device.colorspace) ? none : encoder_init);
      }
      if (auto *amf = dynamic_cast<platf::amf_encode_device_t *>(&device)) {
        if (!amf->initialize_hardware_device() || !amf->init_encoder(self->config, device.colorspace)) {
          return static_cast<int>(amf->initialization_failure);
        }
        return static_cast<int>(amf->finish_encoder_initialization(self->config, device.colorspace) ? none : conversion);
      }
      return static_cast<int>(self->avcodec().initialize_hardware_device() ? none : device_or_capture);
    }

    bool convert(rust_video_converter_t *self, rust_video_image_t *image, rust_video_timestamps_t *timestamps, bool *repeat) {
      self->restore_display();
      const int result = self->device->convert(*image->image);
      self->release_display();
      if (result) {
        return false;
      }
      const auto &converted = self->device->converted_frame;
      *timestamps = {get_age(converted.frame_timestamp), get_age(converted.host_processing_timestamp)};
      *repeat = converted.repeats_previous;
      return true;
    }

    void *get_encoder(rust_video_converter_t *self) {
#if defined(_WIN32) || (defined(__linux__) && defined(SUNSHINE_BUILD_CUDA))
      if (auto *nvenc = dynamic_cast<platf::nvenc_encode_device_t *>(self->device.get())) {
        return static_cast<nvenc::nvenc_encoder *>(nvenc->nvenc)->get();
      }
#endif
#ifdef _WIN32
      if (auto *amf = dynamic_cast<platf::amf_encode_device_t *>(self->device.get())) {
        return static_cast<amf::amf_d3d11 *>(amf->amf)->get();
      }
#endif
      return nullptr;
    }

    AVBufferRef *create_device_context(rust_video_converter_t *self, int derived_type) {
      const auto create = [&]() -> util::Either<avcodec_buffer_t, int> {
        auto *device = &self->avcodec();
        switch (self->mem_type) {
#ifdef _WIN32
          case platf::mem_type_e::dxgi:
            return dxgi_init_avcodec_hardware_input_buffer(device);
#endif
          case platf::mem_type_e::vaapi:
            return vaapi_init_avcodec_hardware_input_buffer(device);
          case platf::mem_type_e::cuda:
            return cuda_init_avcodec_hardware_input_buffer(device);
          case platf::mem_type_e::videotoolbox:
            return vt_init_avcodec_hardware_input_buffer(device);
#ifdef SUNSHINE_BUILD_VULKAN
          case platf::mem_type_e::vulkan:
            return vulkan_init_avcodec_hardware_input_buffer(device);
#endif
          default:
            return -1;
        }
      };
      auto context = create();
      if (context.has_right() || (derived_type != AV_HWDEVICE_TYPE_NONE && self->avcodec().prepare_to_derive_context(derived_type))) {
        return nullptr;
      }
      return context.left().release();
    }

    bool set_frame(rust_video_converter_t *self, AVFrame *frame, AVBufferRef *frames) {
      if (self->avcodec().set_frame(frame, frames)) {
        return false;
      }
      self->avcodec().apply_colorspace();
      return true;
    }

    rust_video_pyrowave_t *create_pyrowave(rust_video_display_t *self, const rust_video_pyrowave_params_t *raw) {
      pyrowave::host::session_params_t params;
      params.width = raw->width;
      params.height = raw->height;
      params.yuv444 = raw->yuv444;
      params.colorspace = to_colorspace(raw->color);
      params.rtx_hdr = raw->rtx_hdr;
      params.framerate = raw->framerate;
      params.bitrate_kbps = raw->bitrate_kbps;
      params.framing = raw->length_prefixed ? pyrowave::policy::framing_e::length_prefixed : pyrowave::policy::framing_e::records;
      params.packetsize = raw->packet_size;
      params.critical_fec_percentage = raw->critical_fec_percentage;
      params.min_parity_shards = raw->min_parity_shards;
      params.critical_fec = raw->critical_fec_percentage > 0;
      auto encoder = pyrowave::host::make_encoder(params, self->display);
      return encoder ? new rust_video_pyrowave_t {std::move(encoder)} : nullptr;
    }

    int encode_pyrowave(rust_video_pyrowave_t *self, rust_video_image_t *image, void *context, rust_write_bytes_t write, std::size_t *critical_bytes) {
      const int result = self->encoder->encode(*image->image, self->frame, *critical_bytes);
      if (result == 0) {
        write(context, self->frame.data(), self->frame.size());
      }
      return result;
    }
  }  // namespace

  void register_backends() {
    static_assert(sizeof(SS_HDR_METADATA) == 26);
    const rust_video_backends_t backends {
      .get_display_names = get_display_names,
      .open_display = open_display,
      .open_synthetic_display = open_synthetic_display,
      .free_display = [](auto *self) {
        delete self;
      },
      .get_geometry = get_geometry,
      .get_input_geometry = get_input_geometry,
      .get_input_output = [](auto *self, void *context, rust_write_bytes_t write) {
        const auto &output = self->display->input_output_name;
        write(context, reinterpret_cast<const std::uint8_t *>(output.data()), output.size());
      },
      .get_refresh_rate = get_refresh_rate,
      .get_adapter = [](auto *self, rust_video_adapter_t *adapter) {
        const auto id = self->display->capture_adapter_id();
        if (id) {
          *adapter = {id->high_part, id->low_part};
        }
        return id.has_value();
      },
      .is_hdr = [](auto *self) {
        return self->display->is_hdr();
      },
      .get_hdr_metadata = [](auto *self, void *metadata) {
        return self->display->get_hdr_metadata(*static_cast<SS_HDR_METADATA *>(metadata));
      },
      .capture = capture,
      .is_event_driven = [](auto *self) {
        return self->display->is_event_driven_capture();
      },
      .request_refresh = [](auto *self) {
        self->display->request_refresh();
      },
      .request_stop = request_stop,
      .prepare_for_reinit = [](auto *self) {
        self->display->prepare_for_reinit();
      },
      .commit_pending_metadata = [](auto *self) {
        return self->display->commit_pending_capture_metadata();
      },
      .is_codec_supported = [](auto *self, rust_str_t codec, const rust_video_config_t *config) {
        return self->display->is_codec_supported({codec.data, codec.length}, to_config(*config));
      },
      .create_image = create_image,
      .free_image = [](auto *self) {
        delete self;
      },
      .fill_placeholder = [](auto *self, rust_video_image_t *image) {
        return self->display->dummy_img(image->image.get()) == 0;
      },
      .get_pixels = [](auto *self, std::size_t *length, std::size_t *row_pitch) -> const std::uint8_t * {
        const auto &image = *self->image;
        *row_pitch = image.row_pitch;
        *length = *row_pitch * image.height;
        return image.data;
      },
      .is_retained = [](auto *self) {
        return self->image.use_count() > 1;
      },
      .create_avcodec = create_avcodec,
      .create_nvenc = [](auto *self, const rust_video_encode_params_t *params) {
        return wrap_device(*self, self->display->make_nvenc_encode_device(static_cast<platf::pix_fmt_e>(params->pix_fmt)), *params);
      },
      .create_amf = [](auto *self, const rust_video_encode_params_t *params) {
        return wrap_device(*self, self->display->make_amf_encode_device(static_cast<platf::pix_fmt_e>(params->pix_fmt)), *params);
      },
      .free_converter = [](auto *self) {
        delete self;
      },
      .initialize = initialize,
      .convert = convert,
      .get_encoder = get_encoder,
      .close = [](auto *self) {
        return static_cast<platf::nvenc_encode_device_t &>(*self->device).prepare_to_destroy();
      },
      .is_converter_codec_supported = [](auto *self, rust_str_t codec, const rust_video_config_t *config) {
        return self->avcodec().is_codec_supported({codec.data, codec.length}, to_config(*config));
      },
      .create_device_context = create_device_context,
      .init_frames_context = [](auto *self, AVHWFramesContext *frames) {
        self->avcodec().init_hwframes(frames);
      },
      .init_codec_options = [](auto *self, AVCodecContext *context, AVDictionary **options) {
        self->avcodec().init_codec_options(context, options);
      },
      .set_frame = set_frame,
      .get_frame = [](auto *self) {
        return self->avcodec().frame;
      },
      .create_pyrowave = create_pyrowave,
      .free_pyrowave = [](auto *self) {
        delete self;
      },
      .encode_pyrowave = encode_pyrowave,
      .set_pyrowave_bitrate = [](auto *self, int bitrate_kbps) {
        self->encoder->set_bitrate(bitrate_kbps);
      },
      .start_pyrowave_frame = [](auto *self, std::int64_t ago_ns) {
        self->encoder->on_frame(clock::now() - std::chrono::nanoseconds {ago_ns});
      },
      .probe_pyrowave = []([[maybe_unused]] const rust_video_adapter_t *adapter, [[maybe_unused]] void *context, [[maybe_unused]] rust_write_bytes_t write) {
#ifdef SUNSHINE_ENABLE_PYROWAVE
        std::string reason;
        const bool supported = pyrowave::host::probe(to_adapter(adapter), reason);
        write(context, reinterpret_cast<const std::uint8_t *>(reason.data()), reason.size());
        return supported;
#else
        return false;
#endif
      },
      .map_output_name = [](rust_str_t name, void *context, rust_write_bytes_t write) {
        const auto mapped = display_device::map_output_name({name.data, name.length});
        write(context, reinterpret_cast<const std::uint8_t *>(mapped.data()), mapped.size());
      },
      .is_output_active = [](rust_str_t name) {
        return display_device::output_is_active({name.data, name.length});
      },
      .set_thread_priority = [](bool critical) {
        platf::adjust_thread_priority(critical ? platf::thread_priority_e::critical : platf::thread_priority_e::high);
      },
      .enable_mouse_keys = platf::enable_mouse_keys,
#ifdef __linux__
      .get_rtx_hdr_peak = []([[maybe_unused]] std::uint32_t *generation) {
#ifdef SUNSHINE_ENABLE_NV_TRUEHDR
        const auto state = platf::rtx_hdr::live_output_metadata_state();
        *generation = state.generation;
        return state.generation ? state.peak_brightness : 0;
#else
        return 0;
#endif
      },
  #ifdef SUNSHINE_BUILD_CUDA
      .has_cuda = true,
  #endif
  #ifdef SUNSHINE_BUILD_VULKAN
      .has_vulkan = true,
  #endif
#endif
#ifdef _WIN32
      .has_active_physical_display = VDISPLAY::has_active_physical_display,
      .get_wgc_adapter = [](rust_video_adapter_t *adapter, void *context, rust_write_bytes_t write_output) {
        const auto identity = platf::dxgi::get_last_wgc_adapter_identity();
        if (identity) {
          *adapter = {identity->luid.HighPart, identity->luid.LowPart};
          write_output(context, reinterpret_cast<const std::uint8_t *>(identity->output_name.data()), identity->output_name.size());
        }
        return identity.has_value();
      },
      .resolve_output_adapter = [](rust_str_t output, rust_video_adapter_t *adapter) {
        const auto resolution = platf::resolve_output_adapter({output.data, output.length});
        if (resolution) {
          *adapter = {resolution.luid->HighPart, resolution.luid->LowPart};
        }
        return static_cast<bool>(resolution);
      },
      .resolve_automatic_output = [](const rust_video_adapter_t *required, rust_video_adapter_t *adapter, void *context, rust_write_bytes_t write_output) {
        const auto output = platf::dxgi::resolve_automatic_capture_output(platf::mem_type_e::dxgi, to_adapter(required));
        if (output) {
          *adapter = {output->adapter_id.high_part, output->adapter_id.low_part};
          write_output(context, reinterpret_cast<const std::uint8_t *>(output->output_name.data()), output->output_name.size());
        }
        return output.has_value();
      },
      .resolve_adapter = [](bool prefer_any, void *context, auto write) {
        const auto resolution = (prefer_any ? platf::resolve_preferred_render_adapter : platf::resolve_adapter)(config::video.adapter_name, config::video.adapter_pnp_id);
        rust_video_adapter_t adapter;
        if (resolution) {
          adapter = {resolution.luid->HighPart, resolution.luid->LowPart};
        }
        const auto status = platf::adapter_resolution_status_name(resolution.status);
        write(context, resolution ? &adapter : nullptr, {status.data(), status.size()}, {resolution.description.data(), resolution.description.size()}, {resolution.pnp_id.data(), resolution.pnp_id.size()});
      },
#endif
    };
    rust_video_set_backends(&backends);
  }
}  // namespace video
