/**
 * @file src/platform/macos/display.cpp
 * @brief The display and encode devices in front of the Rust screen capture.
 */
#include <CoreVideo/CoreVideo.h>

extern "C" {
#include <libavutil/buffer.h>
#include <libavutil/frame.h>
}

#include "src/logging.h"
#include "src/platform/common.h"
#include "src/rust_macos.h"
#include "src/video.h"

namespace platf {
  namespace {
    using frame_t = util::safe_ptr<rust_macos_frame_t, rust_macos_frame_free>;

    struct av_img_t: img_t {
      frame_t frame;

      void store(rust_macos_frame_t *captured) {
        data = captured->data;
        width = captured->width;
        height = captured->height;
        row_pitch = captured->row_pitch;
        pixel_pitch = row_pitch / width;
        frame.reset(captured);
      }
    };

    void free_frame(AVFrame *frame) {
      av_frame_free(&frame);
    }

    // The display outlives it
    struct nv12_zero_device_t: avcodec_encode_device_t {
      rust_macos_capture_t *capture;
      util::safe_ptr<AVFrame, free_frame> av_frame;

      explicit nv12_zero_device_t(rust_macos_capture_t *capture):
          capture {capture} {
        // we never use this pointer, but its existence is checked/used
        // by the platform independent code
        data = this;
      }

      int convert(img_t &img) override {
        const auto &captured = static_cast<av_img_t &>(img).frame;
        if (!captured) {
          return -1;
        }
        const auto pixels = static_cast<CVPixelBufferRef>(captured->pixels);

        // Release any existing CVPixelBuffer previously retained for encoding
        av_buffer_unref(&av_frame->buf[0]);

        // Attach an AVBufferRef to this frame which will retain ownership of the CVPixelBuffer
        // until av_buffer_unref() is called (above) or the frame is freed with av_frame_free().
        //
        // The presence of the AVBufferRef allows FFmpeg to simply add a reference to the buffer
        // rather than having to perform a deep copy of the data buffers in avcodec_send_frame().
        av_frame->buf[0] = av_buffer_create(reinterpret_cast<std::uint8_t *>(CVPixelBufferRetain(pixels)), 0, [](void *, std::uint8_t *data) {
          CVPixelBufferRelease(reinterpret_cast<CVPixelBufferRef>(data));
        }, nullptr, 0);

        // Place a CVPixelBufferRef at data[3] as required by AV_PIX_FMT_VIDEOTOOLBOX
        av_frame->data[3] = reinterpret_cast<std::uint8_t *>(pixels);
        return 0;
      }

      int set_frame(AVFrame *new_frame, AVBufferRef *) override {
        frame = new_frame;
        av_frame.reset(new_frame);
        rust_macos_capture_set_size(capture, new_frame->width, new_frame->height);
        return 0;
      }
    };

    struct av_display_t: display_t {
      util::safe_ptr<rust_macos_capture_t, rust_macos_capture_free> av_capture;

      template<class T>
      bool run(T on_frame) {
        return rust_macos_capture_run(av_capture.get(), &on_frame, [](void *context, rust_macos_frame_t *frame) {
          return (*static_cast<T *>(context))(frame_t {frame});
        });
      }

      capture_e capture(const push_captured_image_cb_t &push_captured_image_cb, const pull_free_image_cb_t &pull_free_image_cb, bool *) override {
        const bool captured = run([&](frame_t frame) {
          std::shared_ptr<img_t> img;
          if (!pull_free_image_cb(img)) {
            return false;
          }
          static_cast<av_img_t &>(*img).store(frame.release());
          return push_captured_image_cb(std::move(img), true);
        });
        return captured ? capture_e::ok : capture_e::error;
      }

      std::shared_ptr<img_t> alloc_img() override {
        return std::make_shared<av_img_t>();
      }

      std::unique_ptr<avcodec_encode_device_t> make_avcodec_encode_device(pix_fmt_e pix_fmt) override {
        switch (pix_fmt) {
          case pix_fmt_e::yuv420p:
            rust_macos_capture_set_pixel_format(av_capture.get(), kCVPixelFormatType_32BGRA);
            return std::make_unique<avcodec_encode_device_t>();
          case pix_fmt_e::nv12:
            rust_macos_capture_set_pixel_format(av_capture.get(), kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            return std::make_unique<nv12_zero_device_t>(av_capture.get());
          case pix_fmt_e::p010:
            rust_macos_capture_set_pixel_format(av_capture.get(), kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange);
            return std::make_unique<nv12_zero_device_t>(av_capture.get());
          default:
            BOOST_LOG(error) << "Unsupported Pixel Format."sv;
            return nullptr;
        }
      }

      int dummy_img(img_t *img) override {
        // Capturing without the permission would never return
        if (!rust_macos_is_screen_capture_allowed()) {
          return 1;
        }
        const bool captured = run([img](frame_t frame) {
          static_cast<av_img_t *>(img)->store(frame.release());
          return false;
        });
        return captured ? 0 : 1;
      }
    };
  }  // namespace

  std::shared_ptr<display_t> display(mem_type_e hwdevice_type, const std::string &display_name, const video::config_t &config, const std::optional<adapter_id_t> &) {
    if (hwdevice_type != mem_type_e::system && hwdevice_type != mem_type_e::videotoolbox) {
      BOOST_LOG(error) << "Could not initialize display with the given hw device type."sv;
      return nullptr;
    }
    auto display = std::make_shared<av_display_t>();
    display->av_capture.reset(rust_macos_capture_new(display_name.c_str(), config.framerate, &display->width, &display->height));
    if (!display->av_capture) {
      return nullptr;
    }
    // We also need set env_width and env_height for absolute mouse coordinates
    display->env_width = display->width;
    display->env_height = display->height;
    return display;
  }

  std::vector<std::string> display_names(mem_type_e) {
    std::vector<std::string> names;
    rust_macos_display_names(&names, rust_write_strings);
    return names;
  }

  bool needs_encoder_reenumeration() {
    // We don't track GPU state, so we will always reenumerate. Fortunately, it is fast on macOS.
    return true;
  }
}  // namespace platf
