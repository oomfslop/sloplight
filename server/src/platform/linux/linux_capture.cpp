/**
 * @file src/platform/linux/linux_capture.cpp
 * @brief Hands the frames of the screen capture in Rust to the encoders.
 */
// local includes
#include "cuda.h"
#include "graphics.h"
#include "src/logging.h"
#include "src/platform/common.h"
#include "src/rust_linux_capture.h"
#include "src/video.h"
#include "vaapi.h"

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

    std::vector<std::string> get_names(source_e source, const rust_linux_capture_bound_t *bound = nullptr) {
      std::vector<std::string> names;
      rust_linux_capture_names(source, bound, &names, [](void *context, const std::uint8_t *data, std::size_t length) {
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
      return get_names(source, &bound);
    }

    class linux_display_t: public display_t {
    public:
      bool init(source_e source, mem_type_e type, const std::string &display_name, const video::config_t &config) {
        mem_type = type;
        keeps_surfaces = source == source_e::wlr && type != mem_type_e::system;
        AVRational rate {config.framerate, 1};
        if (config.framerateX100 > 0) {
          rate = video::framerateX100_to_rational(config.framerateX100);
        }
        const auto render_device = source == source_e::wlr ? resolve_render_device() : ""s;
        const rust_linux_capture_config_t raw_config {
          .display_name = display_name.c_str(),
          .render_device = render_device.c_str(),
          .rate_numerator = rate.num,
          .rate_denominator = rate.den,
        };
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
        if (source == source_e::wlr && !keeps_surfaces) {
          return init_egl(static_cast<wl_display *>(info.wayland_display));
        }
        return true;
      }

      capture_e capture(const push_captured_image_cb_t &push_captured_image_cb, const pull_free_image_cb_t &pull_free_image_cb, bool *cursor) override {
        struct context_t {
          linux_display_t &display;
          const push_captured_image_cb_t &push;
          const pull_free_image_cb_t &pull;
          const bool *cursor;
          std::shared_ptr<img_t> image;
        } context {*this, push_captured_image_cb, pull_free_image_cb, cursor, nullptr};

        const rust_linux_frames_t frames {
          .context = &context,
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
          .push = [](void *context, bool is_captured) {
            auto &self = *static_cast<context_t *>(context);
            if (!is_captured) {
              self.image.reset();
            }
            return self.push(std::move(self.image), is_captured);
          },
        };
        return static_cast<capture_e>(rust_linux_capture_run(capture_handle.get(), &frames));
      }

      std::shared_ptr<img_t> alloc_img() override {
        auto image = std::make_shared<image_t>();
        std::ranges::fill(image->sd.fds, -1);
        image->sequence = 0;
        image->serial = std::numeric_limits<decltype(image->serial)>::max();
        image->width = width;
        image->height = height;
        image->pixel_pitch = 4;
        image->row_pitch = image->pixel_pitch * width;
        return image;
      }

      int dummy_img(img_t *img) override {
        // Images of surfaces are recognized as dummies by the zero sequence number
        if (!keeps_surfaces) {
          allocate(static_cast<image_t &>(*img));
        }
        return 0;
      }

      std::unique_ptr<avcodec_encode_device_t> make_avcodec_encode_device(pix_fmt_e pix_fmt) override {
#ifdef SUNSHINE_BUILD_VAAPI
        if (mem_type == mem_type_e::vaapi) {
          return keeps_surfaces ? va::make_avcodec_encode_device(width, height, 0, 0, true) : va::make_avcodec_encode_device(width, height, false);
        }
#endif

#ifdef SUNSHINE_BUILD_CUDA
        if (mem_type == mem_type_e::cuda) {
          return keeps_surfaces ? cuda::make_avcodec_gl_encode_device(width, height, 0, 0) : cuda::make_avcodec_encode_device(width, height, false);
        }
#endif

        return std::make_unique<avcodec_encode_device_t>();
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
        if (frame.pixels) {
          image.data = frame.data;
          image.row_pitch = frame.row_pitch;
          auto *previous = image.pixels.release();
          image.pixels.reset(frame.pixels);
          frame.pixels = previous;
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
        if (keeps_surfaces) {
          return capture_e::ok;
        }

        const auto rgb = egl::import_source(egl_display.get(), surface);
        image.reset();
        if (!rgb) {
          return capture_e::reinit;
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
        gl::ctx.GetTextureSubImage(texture, 0, 0, 0, 0, width, height, 1, GL_BGRA, GL_UNSIGNED_BYTE, image.memory.size(), image.data);
        gl::ctx.BindTexture(GL_TEXTURE_2D, 0);
        return capture_e::ok;
      }

      // Outlives EGL, which uses its Wayland display
      capture_t capture_handle;
      egl::display_t egl_display;
      egl::ctx_t egl_context;
      mem_type_e mem_type;
      bool keeps_surfaces;
      std::uint64_t sequence = 0;
    };

    bool supports(mem_type_e type, std::initializer_list<mem_type_e> types) {
      return std::ranges::find(types, type) != types.end();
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
