/**
 * @file src/platform/windows/ipc/ipc_session.h
 * @brief The Windows Graphics Capture helper's session for the C++ capture backends.
 */
#pragma once

// standard includes
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <limits>
#include <memory>
#include <string>

// platform includes
#include <winsock2.h>
#include <d3d11.h>
#include <winrt/base.h>

// local includes
#include "src/platform/windows/display.h"
#include "src/rust_ipc.h"
#include "src/video.h"

namespace platf::dxgi {
  inline bool recent_wgc_desktop_switch_grace_active() {
    return rust_ipc_is_desktop_switch_recent();
  }

  inline void note_wgc_desktop_switch() {
    rust_ipc_note_desktop_switch();
  }

  inline bool is_secure_desktop_active() {
    return rust_ipc_is_secure_desktop();
  }

  /**
   * @brief Which helper frame the shared WGC texture holds, for encoders that read it directly.
   */
  class wgc_frame_record_t {
  public:
    explicit wgc_frame_record_t(const rust_ipc_record_t *record):
        _record {record, rust_ipc_free_record} {
    }

    std::uint64_t generation() const {
      return rust_ipc_get_record_generation(_record.get());
    }

    // Call only while holding the shared texture's keyed mutex
    bool read(std::uint64_t &frame_id, std::uint64_t &frame_qpc) const {
      return rust_ipc_read_record(_record.get(), &frame_id, &frame_qpc);
    }

  private:
    std::unique_ptr<const rust_ipc_record_t, decltype(&rust_ipc_free_record)> _record;
  };

  class ipc_session_t {
  public:
    int init(const ::video::config_t &config, const std::string &display_name, ID3D11Device *device, bool advanced_color_capture) {
      const rust_ipc_options_t options {
        .framerate = config.framerate,
        .framerate_x100 = config.framerateX100,
        .dynamic_range = config.dynamicRange != 0,
        .prefer_sdr_10bit = config.prefer_sdr_10bit,
        .force_sdr = config.force_sdr,
        .rtx_hdr_active = config.rtx_hdr_active,
        .vrr_low_latency = config.vrr_low_latency,
        .advanced_color = advanced_color_capture,
      };
      _session.reset(rust_ipc_new(&options, display_name.c_str(), device));
      return _session ? 0 : -1;
    }

    void initialize_if_needed() {
      rust_ipc_initialize(_session.get(), [](const LUID *luid, const char *display_name) {
        set_last_wgc_adapter_luid(*luid, display_name);
      });
    }

    bool set_cursor_visible(bool visible) {
      return rust_ipc_set_cursor_visible(_session.get(), visible);
    }

    void request_stop() noexcept {
      if (_session) {
        rust_ipc_request_stop(_session.get());
      }
    }

    bool stop_requested() const noexcept {
      return rust_ipc_get_state(_session.get()).stop_requested;
    }

    bool should_swap_to_dxgi() const {
      return rust_ipc_get_state(_session.get()).should_swap_to_dxgi;
    }

    bool should_reinit() const {
      return rust_ipc_get_state(_session.get()).should_reinit;
    }

    bool is_initialized() const {
      return rust_ipc_get_state(_session.get()).initialized;
    }

    capture_e wait_for_frame(std::chrono::milliseconds timeout) {
      return static_cast<capture_e>(rust_ipc_wait_for_frame(_session.get(), to_ms(timeout)));
    }

    capture_e lock_frame(winrt::com_ptr<ID3D11Texture2D> &texture, std::uint64_t &frame_qpc) {
      return static_cast<capture_e>(rust_ipc_lock_frame(_session.get(), texture.put(), &frame_qpc));
    }

    capture_e acquire(std::chrono::milliseconds timeout, winrt::com_ptr<ID3D11Texture2D> &texture, std::uint64_t &frame_qpc) {
      return static_cast<capture_e>(rust_ipc_acquire(_session.get(), to_ms(timeout), texture.put(), &frame_qpc));
    }

    void release() {
      rust_ipc_release_frame(_session.get());
    }

    capture_e claim_latest_frame(std::uint64_t &frame_id, std::uint64_t &frame_qpc) {
      return static_cast<capture_e>(rust_ipc_claim_frame(_session.get(), &frame_id, &frame_qpc));
    }

    winrt::com_ptr<ID3D11Texture2D> shared_texture() const {
      return {rust_ipc_get_texture(_session.get(), nullptr), winrt::take_ownership_from_abi};
    }

    // Owned by the session: duplicate it before handing it to another owner
    HANDLE shared_texture_handle() const {
      HANDLE handle = nullptr;
      const winrt::com_ptr<ID3D11Texture2D> texture {rust_ipc_get_texture(_session.get(), &handle), winrt::take_ownership_from_abi};
      return handle;
    }

    bool peek_shared_texture_desc(D3D11_TEXTURE2D_DESC &desc) const {
      const auto texture = shared_texture();
      if (texture) {
        texture->GetDesc(&desc);
      }
      return static_cast<bool>(texture);
    }

    std::shared_ptr<wgc_frame_record_t> frame_record() const {
      const auto *record = rust_ipc_get_record(_session.get());
      return record ? std::make_shared<wgc_frame_record_t>(record) : nullptr;
    }

    // From any thread
    bool set_activity_admission_fps(int fps) {
      return rust_ipc_set_admission_fps(_session.get(), fps);
    }

  private:
    static std::uint32_t to_ms(std::chrono::milliseconds timeout) {
      return static_cast<std::uint32_t>(std::clamp<std::int64_t>(timeout.count(), 0, std::numeric_limits<std::int32_t>::max()));
    }

    std::unique_ptr<rust_ipc_session_t, decltype(&rust_ipc_free)> _session {nullptr, rust_ipc_free};
  };
}  // namespace platf::dxgi
