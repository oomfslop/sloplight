#include "display_frame_push.h"

#include "misc.h"
#include "src/logging.h"
#include "frame_push_capture_policy.h"
#include "virtual_display.h"

#include <algorithm>
#include <chrono>
#include <memory>

namespace platf::dxgi {
  namespace {
    constexpr std::uint32_t kCaptureMutexTimeoutMs = 3000;
    constexpr std::uint32_t kMaxFramePollMs = 100;

    DXGI_FORMAT dxgi_format(const std::uint32_t format) {
      return static_cast<DXGI_FORMAT>(format);
    }
  }

  display_frame_push_vram_t::~display_frame_push_vram_t() {
    stop_session();
  }

  int display_frame_push_vram_t::init(
    const ::video::config_t &config,
    const std::string &display_name,
    const std::optional<LUID> &required_adapter_luid
  ) {
    stop_requested_.store(false, std::memory_order_release);
    // An input-envelope change does not alter the leased output or ring. Keep
    // capture active while the monitor verifies the target and publishes new geometry.
    if (display_base_t::init(config, display_name, true, required_adapter_luid, true) != 0) return -1;

    const auto target = VDISPLAY::frame_push_target_for_output(display_name);
    if (!target || !target->lease_id || !target->display_id || !target->display_generation ||
        !target->width || !target->height || target->control_device_path.empty()) {
      BOOST_LOG(debug) << "Frame-push initialization rejected: no owner-authenticated live target was returned.";
      return -1;
    }
    if (!frame_push::policy::target_matches_capture_output(
          target->width, target->height, target->adapter_luid_low_part, target->adapter_luid_high_part,
          static_cast<std::uint32_t>(width_before_rotation), static_cast<std::uint32_t>(height_before_rotation),
          captured_adapter_luid.LowPart, captured_adapter_luid.HighPart)) {
      BOOST_LOG(debug) << "Frame-push initialization rejected: active IddCx target does not match the selected DXGI output mode/adapter.";
      return -1;
    }
    if (!frame_push::policy::supports_capture_color_mode(
          target->format, target->color_space, captured_hdr_state_valid,
          static_cast<std::uint32_t>(captured_color_desc.ColorSpace))) {
      BOOST_LOG(debug) << "Frame-push initialization rejected: only verified SDR P709 capture is currently supported.";
      return -1;
    }

    capture_format = dxgi_format(target->format);
    if (!device || !device_ctx || device_ctx->GetType() != D3D11_DEVICE_CONTEXT_IMMEDIATE) {
      BOOST_LOG(debug) << "Frame-push initialization rejected: capture device has no immediate context.";
      return -1;
    }

    rust_frame_push_target_t request {
      .lease_id = target->lease_id,
      .display_id = target->display_id,
      .display_generation = target->display_generation,
      .width = target->width,
      .height = target->height,
      .format = target->format,
      .color_space = target->color_space,
      .adapter_luid_low_part = target->adapter_luid_low_part,
      .adapter_luid_high_part = target->adapter_luid_high_part,
    };
    std::copy(target->owner_capability.begin(), target->owner_capability.end(), std::begin(request.owner_capability));
    session_.reset(rust_frame_push_start(device.get(), device_ctx.get(), &request, target->control_device_path.c_str()));
    if (!session_) {
      return -1;
    }
    last_frame_at_ = std::chrono::steady_clock::now();
    return 0;
  }

  void display_frame_push_vram_t::request_capture_stop() noexcept {
    stop_requested_.store(true, std::memory_order_release);
  }

  void display_frame_push_vram_t::stop_session() {
    request_capture_stop();
    last_frame_at_ = {};
    session_.reset();
  }

  void display_frame_push_vram_t::prepare_for_reinit() {
    stop_session();
    display_base_t::prepare_for_reinit();
  }

  capture_e display_frame_push_vram_t::snapshot(
    const pull_free_image_cb_t &pull_free_image_cb,
    std::shared_ptr<platf::img_t> &img_out,
    const std::chrono::milliseconds timeout,
    const bool
  ) {
    if (stop_requested_.load(std::memory_order_acquire)) return capture_e::interrupted;
    if (!session_) return capture_e::reinit;
    const auto poll_ms = static_cast<std::uint32_t>((std::clamp<std::int64_t>)(timeout.count(), 0, kMaxFramePollMs));
    Microsoft::WRL::ComPtr<ID3D11Texture2D> pixels;
    std::uint64_t acquired_qpc = 0;
    const auto status = rust_frame_push_get_frame(session_.get(), poll_ms, &pixels, &acquired_qpc);
    if (stop_requested_.load(std::memory_order_acquire)) return capture_e::interrupted;
    if (status == RUST_FRAME_PUSH_NO_FRAME) {
      if (last_frame_at_ != std::chrono::steady_clock::time_point {} &&
          frame_push::policy::producer_stalled(std::chrono::duration_cast<std::chrono::milliseconds>(
            std::chrono::steady_clock::now() - last_frame_at_
          ))) {
        BOOST_LOG(warning) << "Frame-push producer stopped publishing; restarting capture through the selector.";
        stop_session();
        return capture_e::reinit;
      }
      return capture_e::timeout;
    }
    if (status != RUST_FRAME_PUSH_FRAME) return capture_e::reinit;
    last_frame_at_ = std::chrono::steady_clock::now();

    if (!pull_free_image_cb(img_out)) return capture_e::interrupted;
    const auto image = std::static_pointer_cast<img_d3d_t>(img_out);
    if (!image || complete_img(image.get(), false) != 0) return capture_e::error;
    if (!image->capture_mutex || !image->capture_texture || image->format != capture_format ||
        image->width != width_before_rotation || image->height != height_before_rotation) return capture_e::reinit;

    const HRESULT acquired = image->capture_mutex->AcquireSync(0, kCaptureMutexTimeoutMs);
    if (acquired != S_OK && acquired != WAIT_ABANDONED) {
      BOOST_LOG(error) << "Frame-push could not acquire the encoder image mutex [0x"sv
                       << util::hex(acquired).to_string_view() << ']';
      return capture_e::error;
    }
    auto release_capture_mutex = util::fail_guard([&]() {
      const HRESULT released = image->capture_mutex->ReleaseSync(0);
      if (FAILED(released)) {
        BOOST_LOG(warning) << "Frame-push failed to release the encoder image mutex [0x"sv
                           << util::hex(released).to_string_view() << ']';
      }
    });

    D3D11_TEXTURE2D_DESC source_desc {};
    pixels->GetDesc(&source_desc);
    if (source_desc.Width != image->width || source_desc.Height != image->height ||
        source_desc.Format != image->format || source_desc.SampleDesc.Count != 1) return capture_e::reinit;

    const auto host_processing_timestamp = std::chrono::steady_clock::now();
    const auto host_processing_qpc = qpc_counter();
    device_ctx->CopyResource(image->capture_texture.get(), pixels.Get());
    device_ctx->Flush();
    if (FAILED(device->GetDeviceRemovedReason())) return capture_e::reinit;
    image->blank = false;
    const auto frame_timestamp = host_processing_timestamp -
      qpc_time_difference(host_processing_qpc, static_cast<std::int64_t>(acquired_qpc));
    img_out->frame_timestamp = frame_timestamp;
    img_out->host_processing_timestamp = host_processing_timestamp;
    img_out->capture_pacing_timestamp = host_processing_timestamp;
    return capture_e::ok;
  }

  capture_e display_frame_push_vram_t::release_snapshot() {
    // The session releases the producer keyed mutex after making its private
    // copy; this display adapter never returns a live shared-ring slot.
    return capture_e::ok;
  }
}
