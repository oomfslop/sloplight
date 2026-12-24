/**
 * @file src/platform/linux/linux_capture.cpp
 * @brief Hands the frames of the screen capture in Rust to the encoders.
 */
// standard includes
#include <algorithm>
#include <limits>
#include <ranges>
#include <span>

// local includes
#include "capture_status.h"
#include "cuda.h"
#include "gamescopegrab.h"
#include "graphics.h"
#include "private_display_capture_policy.h"
#include "src/drm_timing_trace.h"
#include "src/logging.h"
#include "src/platform/common.h"
#include "src/rust.h"
#include "src/rust_linux_capture.h"
#include "src/video.h"
#include "vaapi.h"
#include "vulkan_encode.h"

using namespace std::literals;

namespace platf {
  namespace {
    using source_e = rust_linux_capture_source_e;
    using capture_t = util::safe_ptr<rust_linux_capture_t, rust_linux_capture_free>;
    using pixels_t = util::safe_ptr<rust_linux_pixels_t, rust_linux_pixels_free>;

    struct image_t: egl::img_descriptor_t {
      std::vector<std::uint8_t> memory;
      pixels_t pixels {rust_linux_pixels_new()};
    };

    std::chrono::steady_clock::time_point to_time_point(std::uint64_t ns) {
      return std::chrono::steady_clock::time_point {std::chrono::nanoseconds {ns}};
    }

    bool query_dmabufs(void *context, void *wayland_display, const std::uint32_t *fourccs, std::size_t count, void *formats, rust_linux_add_dmabuf_t add);

    using capture_config_t = std::pair<std::string, rust_linux_capture_config_t>;

    // The first keeps the active output of the second
    capture_config_t make_config(mem_type_e type) {
      capture_config_t config {config::get_active_output_name(), {.display_name = "", .render_device = "", .application_id = PROJECT_FQDN}};
      config.second.kms = {
        .needs_cuda_import = type == mem_type_e::cuda,
        .is_nvenc_forced = config::video.encoder == "nvenc" || config::video.encoder == "nvenc_legacy",
        .skips_nvidia = type == mem_type_e::vaapi,
#ifdef SUNSHINE_BUILD_X11
        .avoids_non_atomic = window_system == window_system_e::X11 && config::video.capture != "kms",
#endif
#if defined(SUNSHINE_BUILD_FLATPAK) || defined(SUNSHINE_BUILD_APPIMAGE)
        .is_sandboxed = true,
#endif
        .trace = [](const char *record, std::size_t length) {
          auto &writer = drm_timing_trace::writer();
          writer.write({record, length});
          return writer.available();
        },
      };
      config.second.query_dmabufs = query_dmabufs;
      return config;
    }

    std::vector<std::string> get_names(source_e source, mem_type_e type = mem_type_e::unknown, const rust_linux_capture_bound_t *bound = nullptr) {
      auto [active_output, config] = make_config(type);
      config.kms.active_output = active_output.c_str();
      config.is_elevated = source == source_e::portal && has_elevated_privileges(true);
      std::vector<std::string> names;
      rust_linux_capture_names(source, &config, bound, &names, [](void *context, const std::uint8_t *data, std::size_t length) {
        static_cast<std::vector<std::string> *>(context)->emplace_back(reinterpret_cast<const char *>(data), length);
      });
      return names;
    }

    std::vector<std::string> get_names_until(source_e source, std::chrono::steady_clock::time_point deadline, std::function<bool()> allowed) {
      const rust_linux_capture_bound_t bound {
        .deadline_ns = static_cast<std::uint64_t>(std::chrono::nanoseconds {deadline.time_since_epoch()}.count()),
        .context = &allowed,
        .is_allowed = [](void *context) {
          auto &allowed = *static_cast<std::function<bool()> *>(context);
          return !allowed || allowed();
        },
      };
      return get_names(source, mem_type_e::unknown, &bound);
    }

    bool supports(mem_type_e type, std::initializer_list<mem_type_e> types) {
      return std::ranges::find(types, type) != types.end();
    }

    class linux_display_t: public display_t {
    public:
      bool init(source_e source, mem_type_e type, const std::string &display_name, const video::config_t &config) {
        mem_type = type;
        is_pipewire = source == source_e::portal || source == source_e::kwin || source == source_e::gamescope;
        // PipeWire decides once it knows what can be imported
        encodes_surfaces = source == source_e::kms ? supports(type, {mem_type_e::vaapi, mem_type_e::cuda, mem_type_e::vulkan}) :
                                                     source == source_e::wlr && type != mem_type_e::system;
        AVRational rate {config.framerate, 1};
        if (config.framerateX100 > 0) {
          rate = video::framerateX100_to_rational(config.framerateX100);
        }
        const auto render_device = source == source_e::wlr || source == source_e::kms ? resolve_render_device() : ""s;
        auto [active_output, raw_config] = make_config(type);
        raw_config.kms.active_output = active_output.c_str();
        raw_config.display_name = display_name.c_str();
        raw_config.render_device = render_device.c_str();
        raw_config.wants_hdr = config.dynamicRange && !config.force_sdr;
        raw_config.context = this;
        raw_config.width = config.width;
        raw_config.height = config.height;
        raw_config.rate_numerator = rate.num;
        raw_config.rate_denominator = rate.den;
        rust_linux_capture_info_t info;
        capture_handle.reset(rust_linux_capture_open(source, &raw_config, &info));
        if (!capture_handle) {
          return false;
        }
        offset_x = info.offset_x;
        offset_y = info.offset_y;
        env_width = info.env_width;
        env_height = info.env_height;
        env_logical_width = info.env_logical_width;
        env_logical_height = info.env_logical_height;
        width = info.width;
        height = info.height;
        logical_width = info.logical_width;
        logical_height = info.logical_height;
        image_offset_x = info.image_offset_x;
        image_offset_y = info.image_offset_y;
        input_output_name = info.output_name;
        renderer = info.renderer;
        renderer_path = info.renderer_path;
        refuses_hdr = info.refuses_hdr;
        if (source == source_e::kms && encodes_surfaces) {
#ifdef SUNSHINE_BUILD_VAAPI
          if (type == mem_type_e::vaapi && !va::validate(renderer)) {
            BOOST_LOG(warning) << "Monitor "sv << display_name << " doesn't support hardware encoding. Reverting back to GPU -> RAM -> GPU"sv;
            encodes_surfaces = false;
          }
#endif
#ifndef SUNSHINE_BUILD_CUDA
          if (type == mem_type_e::cuda) {
            BOOST_LOG(warning) << "Attempting to use NVENC without CUDA support. Reverting back to GPU -> RAM -> GPU"sv;
            encodes_surfaces = false;
          }
#endif
        }
        if (encodes_surfaces || is_pipewire || source == source_e::x11) {
          return true;
        }
        if (source == source_e::kms) {
          gbm.reset(gbm::create_device(renderer));
          if (!gbm) {
            BOOST_LOG(error) << "Couldn't create GBM device: ["sv << util::hex(eglGetError()).to_string_view() << ']';
            return false;
          }
          return init_egl(gbm.get());
        }
        return init_egl(static_cast<wl_display *>(info.wayland_display));
      }

      capture_e capture(const push_captured_image_cb_t &push_captured_image_cb, const pull_free_image_cb_t &pull_free_image_cb, bool *cursor) override {
        std::optional<linux_capture_status::managed_capture_scope> observed_capture;
        if (is_event_driven_capture()) {
          observed_capture.emplace();
        }

        struct context_t {
          linux_display_t &display;
          const push_captured_image_cb_t &push;
          const pull_free_image_cb_t &pull;
          const bool *cursor;
          std::shared_ptr<img_t> image;
        } context {*this, push_captured_image_cb, pull_free_image_cb, cursor, nullptr};

        const rust_linux_frames_t frames {
          .context = &context,
          .keeps_surfaces = encodes_surfaces || is_pipewire,
          .has_cursor = [](void *context) {
            return *static_cast<context_t *>(context)->cursor;
          },
          .pull = [](void *context) {
            auto &self = *static_cast<context_t *>(context);
            return self.pull(self.image);
          },
          .fill = [](void *context, rust_linux_frame_t *frame) {
            auto &self = *static_cast<context_t *>(context);
            return static_cast<int>(self.display.fill(static_cast<image_t &>(*self.image), *frame));
          },
          .push = [](void *context, bool is_captured, std::uint64_t pacing_ns) {
            auto &self = *static_cast<context_t *>(context);
            if (!is_captured) {
              self.image.reset();
            } else if (pacing_ns) {
              self.image->capture_pacing_timestamp = to_time_point(pacing_ns);
            }
            return self.push(std::move(self.image), is_captured);
          },
        };
        return static_cast<capture_e>(rust_linux_capture_run(capture_handle.get(), &frames));
      }

      bool is_event_driven_capture() const override {
        return rust_linux_capture_is_event_driven(capture_handle.get());
      }

      void request_refresh() override {
        rust_linux_capture_request_refresh(capture_handle.get());
      }

      bool commit_pending_capture_metadata() override {
        return rust_linux_capture_commit_pending_metadata(capture_handle.get());
      }

      bool is_codec_supported(std::string_view, const video::config_t &config) override {
        return !refuses_hdr || !config.dynamicRange || config.force_sdr;
      }

      bool is_hdr() override {
        return rust_linux_capture_is_hdr(capture_handle.get());
      }

      bool get_hdr_metadata(SS_HDR_METADATA &metadata) override {
        static_assert(sizeof(metadata) == 26);
        return rust_linux_capture_get_hdr_metadata(capture_handle.get(), &metadata);
      }

      std::shared_ptr<img_t> alloc_img() override {
        auto image = std::make_shared<image_t>();
        std::ranges::fill(image->sd.fds, -1);
        image->sequence = 0;
        image->serial = std::numeric_limits<decltype(image->serial)>::max();
        image->capture_render_device = renderer_path;
        image->capture_offset_x = image_offset_x;
        image->capture_offset_y = image_offset_y;
        image->width = width;
        image->height = height;
        image->pixel_pitch = 4;
        image->row_pitch = image->pixel_pitch * width;
        return image;
      }

      int dummy_img(img_t *img) override {
        // Images of surfaces are recognized as dummies by the zero sequence number
        if (!encodes_surfaces || is_pipewire) {
          allocate(static_cast<image_t &>(*img));
        }
        return 0;
      }

      std::unique_ptr<avcodec_encode_device_t> make_avcodec_encode_device(pix_fmt_e pix_fmt) override {
#ifdef SUNSHINE_BUILD_VAAPI
        if (mem_type == mem_type_e::vaapi) {
          if (!encodes_surfaces) {
            return va::make_avcodec_encode_device(width, height, false);
          }
          if (renderer < 0) {
            return va::make_avcodec_encode_device(width, height, image_offset_x, image_offset_y, true);
          }
          return va::make_avcodec_encode_device(width, height, dup(renderer), image_offset_x, image_offset_y, true);
        }
#endif

#ifdef SUNSHINE_BUILD_VULKAN
        if (mem_type == mem_type_e::vulkan && encodes_surfaces) {
          return vk::make_avcodec_encode_device_vram(width, height, image_offset_x, image_offset_y, renderer_path);
        }
#endif

#ifdef SUNSHINE_BUILD_CUDA
        if (mem_type == mem_type_e::cuda) {
          return encodes_surfaces ? cuda::make_avcodec_gl_encode_device(width, height, image_offset_x, image_offset_y) : cuda::make_avcodec_encode_device(width, height, false);
        }
#endif

        return std::make_unique<avcodec_encode_device_t>();
      }

#ifdef SUNSHINE_BUILD_CUDA
      std::unique_ptr<nvenc_encode_device_t> make_nvenc_encode_device(pix_fmt_e pix_fmt) override {
        // Only KMS has a renderer
        if (mem_type == mem_type_e::cuda && encodes_surfaces && renderer >= 0) {
          return cuda::make_nvenc_gl_encode_device(width, height, image_offset_x, image_offset_y, pix_fmt);
        }
        return nullptr;
      }
#endif

      // Trusts the device of the compositor instead of the GPUs of the machine: others may be idle
      bool add_dmabufs(wl_display *wayland_display, std::span<const std::uint32_t> fourccs, void *formats, rust_linux_add_dmabuf_t add) {
        auto display = egl::make_display(wayland_display);
        if (!display) {
          return false;
        }
        const char *vendor = eglQueryString(display.get(), EGL_VENDOR);
        const bool is_nvidia = vendor && std::string_view {vendor}.contains("NVIDIA");
        if (is_nvidia) {
          BOOST_LOG(info) << "[pipewire] NVIDIA Wayland EGL device detected - DMA-BUF will be enabled for CUDA"sv;
        } else {
          BOOST_LOG(info) << "[pipewire] Non-NVIDIA Wayland EGL device detected - CUDA will use memory buffers"sv;
        }
        // CUDA can't import the buffers of another GPU
        if (!supports(mem_type, {mem_type_e::vaapi, mem_type_e::vulkan}) && !(mem_type == mem_type_e::cuda && is_nvidia)) {
          return true;
        }
        if (!eglQueryDmaBufFormatsEXT || !eglQueryDmaBufModifiersEXT) {
          return true;
        }
        EGLint count = 0;
        eglQueryDmaBufFormatsEXT(display.get(), 0, nullptr, &count);
        std::vector<EGLint> importable(count);
        eglQueryDmaBufFormatsEXT(display.get(), count, importable.data(), &count);
        for (const auto fourcc : fourccs) {
          if (std::ranges::find(importable, static_cast<EGLint>(fourcc)) == importable.end()) {
            continue;
          }
          EGLint modifier_count = 0;
          eglQueryDmaBufModifiersEXT(display.get(), fourcc, 0, nullptr, nullptr, &modifier_count);
          std::vector<EGLuint64KHR> modifiers(modifier_count);
          eglQueryDmaBufModifiersEXT(display.get(), fourcc, modifier_count, modifiers.data(), nullptr, &modifier_count);
          add(formats, fourcc, modifiers.data(), modifiers.size());
          encodes_surfaces = true;
        }
        return true;
      }

    private:
      static void allocate(image_t &image) {
        image.memory.resize(static_cast<std::size_t>(image.height) * image.row_pitch);
        image.data = image.memory.data();
      }

      bool init_egl(std::variant<gbm::gbm_t::pointer, wl_display *, _XDisplay *> native_display) {
        egl_display = egl::make_display(native_display);
        if (!egl_display) {
          return false;
        }
        auto context = egl::make_ctx(egl_display.get());
        if (!context) {
          return false;
        }
        egl_context = std::move(*context);
        return true;
      }

      capture_e fill(image_t &image, rust_linux_frame_t &frame) {
        // The encoders skip images without one as dummies
        image.sequence = ++sequence;
        image.frame_timestamp = to_time_point(frame.timestamp_ns);
        if (frame.host_processing_ns) {
          image.host_processing_timestamp = to_time_point(frame.host_processing_ns);
        }
        if (frame.pixels) {
          image.data = frame.data;
          image.row_pitch = frame.row_pitch;
          auto *previous = image.pixels.release();
          image.pixels.reset(frame.pixels);
          frame.pixels = previous;
          image.reset();
          return capture_e::ok;
        }

        image.reset();
        auto &surface = image.sd;
        surface.width = frame.width;
        surface.height = frame.height;
        surface.fourcc = frame.fourcc;
        surface.modifier = frame.modifier;
        std::ranges::copy(frame.fds, surface.fds);
        std::ranges::copy(frame.pitches, surface.pitches);
        std::ranges::copy(frame.offsets, surface.offsets);
        surface.direct_import_required = frame.requires_direct_import;
        if (encodes_surfaces || is_pipewire) {
          if (gamma_lut_serial != frame.gamma_serial) {
            gamma_lut_serial = frame.gamma_serial;
            gamma_lut.reset();
            if (frame.gamma_length) {
              const auto entries = std::span {frame.gamma, frame.gamma_length} | std::views::transform([](const auto &entry) {
                return std::to_array(entry);
              });
              gamma_lut = std::make_shared<const egl::img_descriptor_t::gamma_lut_t>(entries.begin(), entries.end());
            }
          }
          image.crtc_gamma_lut = gamma_lut;
          image.crtc_gamma_lut_serial = gamma_lut_serial;
          fill_cursor(image, frame.cursor);
          return capture_e::ok;
        }

        const auto rgb = gbm ? rgb_import.prepare(egl_display.get(), gbm.get(), surface) : egl::import_source(egl_display.get(), surface);
        image.reset();
        if (!rgb) {
          return gbm ? capture_e::error : capture_e::reinit;
        }
        const auto texture = (*rgb)->tex[0];
        gl::ctx.BindTexture(GL_TEXTURE_2D, texture);
        // Don't remove these lines, see https://github.com/LizardByte/Sunshine/issues/453
        int w;
        int h;
        gl::ctx.GetTexLevelParameteriv(GL_TEXTURE_2D, 0, GL_TEXTURE_WIDTH, &w);
        gl::ctx.GetTexLevelParameteriv(GL_TEXTURE_2D, 0, GL_TEXTURE_HEIGHT, &h);
        BOOST_LOG(debug) << "width and height: w "sv << w << " h "sv << h;
        allocate(image);
        gl::ctx.GetTextureSubImage(texture, 0, image_offset_x, image_offset_y, 0, width, height, 1, GL_BGRA, GL_UNSIGNED_BYTE, image.memory.size(), image.data);
        gl::ctx.BindTexture(GL_TEXTURE_2D, 0);
        frame.data = image.data;
        frame.row_pitch = image.row_pitch;
        frame.width = image.width;
        frame.height = image.height;
        return capture_e::ok;
      }

      // The encoder blends it
      static void fill_cursor(image_t &image, const rust_linux_cursor_t *cursor) {
        if (!cursor) {
          image.data = nullptr;
          return;
        }
        if (image.serial != cursor->serial) {
          image.buffer.assign(cursor->pixels, cursor->pixels + cursor->length);
          image.serial = cursor->serial;
        }
        image.x = cursor->x;
        image.y = cursor->y;
        image.src_w = cursor->source_width;
        image.src_h = cursor->source_height;
        image.width = cursor->width;
        image.height = cursor->height;
        image.row_pitch = image.pixel_pitch * image.width;
        image.data = image.buffer.data();
      }

      // Outlives EGL, which uses its Wayland display or its renderer
      capture_t capture_handle;
      gbm::gbm_t gbm;
      egl::display_t egl_display;
      egl::ctx_t egl_context;
      egl::rgb_import_t rgb_import;
      mem_type_e mem_type;
      bool is_pipewire;
      bool encodes_surfaces;
      std::uint64_t sequence = 0;
      int image_offset_x;
      int image_offset_y;
      int renderer;
      std::string renderer_path;
      bool refuses_hdr;
      std::shared_ptr<const egl::img_descriptor_t::gamma_lut_t> gamma_lut;
      std::uint64_t gamma_lut_serial = 0;
    };

    bool query_dmabufs(void *context, void *wayland_display, const std::uint32_t *fourccs, std::size_t count, void *formats, rust_linux_add_dmabuf_t add) {
      return static_cast<linux_display_t *>(context)->add_dmabufs(static_cast<wl_display *>(wayland_display), {fourccs, count}, formats, add);
    }
  }  // namespace

#ifdef SUNSHINE_BUILD_WAYLAND
  std::vector<std::string> wl_display_names() {
    return get_names(source_e::wlr);
  }

  std::vector<std::string> wl_display_names_for_restore(std::chrono::steady_clock::time_point deadline, const std::function<bool()> &allowed) {
    return get_names_until(source_e::wlr, deadline, allowed);
  }

  std::shared_ptr<display_t> wl_display(mem_type_e hwdevice_type, const std::string &display_name, const video::config_t &config) {
    if (!supports(hwdevice_type, {mem_type_e::system, mem_type_e::vaapi, mem_type_e::cuda})) {
      BOOST_LOG(error) << "[wlgrab] Could not initialize display with the given hw device type."sv;
      return nullptr;
    }
    auto display = std::make_shared<linux_display_t>();
    return display->init(source_e::wlr, hwdevice_type, display_name, config) ? display : nullptr;
  }
#endif

#ifdef SUNSHINE_BUILD_KWIN
  bool kwin_available() {
    return rust_linux_capture_is_available(source_e::kwin);
  }

  std::vector<std::string> kwin_display_names() {
    const bool retain_kms_capability = linux_private_display_capture::retain_kms_capability(
      config::video.capture.empty() && rust_linux_display_is_kernel_pool_available()
    );
    if (linux_private_display_capture::use_dummy_compositor_names(has_elevated_privileges(false), retain_kms_capability)) {
      // KWin refuses a process with capabilities, but dropping them now would break KMS.
      // The displays are enumerated again after the encoder probes
      return {""};
    }
    return get_names(source_e::kwin);
  }

  std::vector<std::string> kwin_display_names_for_restore(std::chrono::steady_clock::time_point deadline, const std::function<bool()> &allowed) {
    return get_names_until(source_e::kwin, deadline, allowed);
  }

  std::shared_ptr<display_t> kwin_display(mem_type_e hwdevice_type, const std::string &display_name, const video::config_t &config) {
    if (!supports(hwdevice_type, {mem_type_e::system, mem_type_e::vaapi, mem_type_e::cuda, mem_type_e::vulkan})) {
      BOOST_LOG(error) << "[kwingrab] Could not initialize pipewire-based display with the given hw device type."sv;
      return nullptr;
    }
    auto display = std::make_shared<linux_display_t>();
    return display->init(source_e::kwin, hwdevice_type, display_name, config) ? display : nullptr;
  }
#endif

#ifdef SUNSHINE_BUILD_GAMESCOPE
  bool gamescope_available() {
    return rust_linux_capture_is_available(source_e::gamescope);
  }

  std::shared_ptr<display_t> gamescope_display(mem_type_e hwdevice_type, const std::string &display_name, const video::config_t &config) {
    if (!supports(hwdevice_type, {mem_type_e::system, mem_type_e::vaapi, mem_type_e::cuda, mem_type_e::vulkan})) {
      BOOST_LOG(error) << "[gamescope] Unsupported capture memory type"sv;
      return nullptr;
    }
    if (config.dynamicRange && !config.force_sdr && !supports(hwdevice_type, {mem_type_e::vaapi, mem_type_e::vulkan})) {
      BOOST_LOG(error) << "[gamescope] HDR capture requires the VAAPI or Vulkan DMA-BUF path."sv;
      return nullptr;
    }
    auto display = std::make_shared<linux_display_t>();
    return display->init(source_e::gamescope, hwdevice_type, display_name, config) ? display : nullptr;
  }
#endif

#ifdef SUNSHINE_BUILD_PORTAL
  std::vector<std::string> portal_display_names() {
    return get_names(source_e::portal);
  }

  std::shared_ptr<display_t> portal_display(mem_type_e hwdevice_type, const std::string &display_name, const video::config_t &config) {
    if (!supports(hwdevice_type, {mem_type_e::system, mem_type_e::vaapi, mem_type_e::cuda, mem_type_e::vulkan})) {
      BOOST_LOG(error) << "[portalgrab] Could not initialize pipewire-based display with the given hw device type."sv;
      return nullptr;
    }
    // The portal refuses processes with capabilities
    if (has_elevated_privileges(true) && !drop_elevated_privileges(true)) {
      BOOST_LOG(error) << "[portalgrab] Refusing portal capture after the permanent capability drop failed."sv;
      return nullptr;
    }
    auto display = std::make_shared<linux_display_t>();
    return display->init(source_e::portal, hwdevice_type, display_name, config) ? display : nullptr;
  }
#endif

#ifdef SUNSHINE_BUILD_DRM
  std::vector<std::string> kms_display_names(mem_type_e hwdevice_type) {
    if (!gbm::create_device) {
      BOOST_LOG(warning) << "libgbm not initialized"sv;
      return {};
    }
    return get_names(source_e::kms, hwdevice_type);
  }

  std::shared_ptr<display_t> kms_display(mem_type_e hwdevice_type, const std::string &display_name, const video::config_t &config) {
    if (!gbm::create_device) {
      BOOST_LOG(warning) << "libgbm not initialized"sv;
      return nullptr;
    }
    auto display = std::make_shared<linux_display_t>();
    return display->init(source_e::kms, hwdevice_type, display_name, config) ? display : nullptr;
  }
#endif

  std::vector<std::string> x11_display_names() {
    return get_names(source_e::x11);
  }

  std::shared_ptr<display_t> x11_display(mem_type_e hwdevice_type, const std::string &display_name, const video::config_t &config) {
    if (!supports(hwdevice_type, {mem_type_e::system, mem_type_e::vaapi, mem_type_e::cuda})) {
      BOOST_LOG(error) << "Could not initialize x11 display with the given hw device type"sv;
      return nullptr;
    }
    auto display = std::make_shared<linux_display_t>();
    return display->init(source_e::x11, hwdevice_type, display_name, config) ? display : nullptr;
  }
}  // namespace platf
