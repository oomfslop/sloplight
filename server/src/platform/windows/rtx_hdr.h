/**
 * @file src/platform/windows/rtx_hdr.h
 * @brief RTX HDR for the C++ converter.
 */
#pragma once

#include "src/rust_rtx_hdr.h"

#include <memory>
#include <string>

namespace platf::rtx_hdr {
  struct frame_state_t {
    bool enabled = false;
    int contrast = 100;
    int saturation = 100;
    int middle_gray = 50;
    float sdr_white_nits = 100.0f;
    int peak_brightness = 1000;
    std::string source;
    bool foreground_matches = false;
    std::string foreground_source;
  };

  struct live_output_metadata_state_t {
    std::uint32_t generation;
    int peak_brightness;
  };

  inline live_output_metadata_state_t live_output_metadata_state() {
    const auto peak = rust_rtx_hdr_get_live_peak();
    return {peak.generation, peak.nits};
  }

  class runtime_t {
  public:
    frame_state_t update_for_frame(const RECT &display) {
      rust_rtx_hdr_state_t state {};
      rust_rtx_hdr_update(runtime.get(), &display, &state);
      return {
        state.enabled,
        state.contrast,
        state.saturation,
        state.middle_gray,
        state.sdr_white_nits,
        state.peak_brightness,
        {state.source.data, state.source.length},
        state.app_visible,
        {state.foreground.data, state.foreground.length},
      };
    }

  private:
    std::unique_ptr<rust_rtx_hdr_t, decltype(&rust_rtx_hdr_free)> runtime {rust_rtx_hdr_create(), rust_rtx_hdr_free};
  };
}  // namespace platf::rtx_hdr

namespace platf::dxgi {
  struct truehdr_params_t {
    int contrast = 100;
    int saturation = 100;
    int middle_gray = 50;
    int peak_brightness = 1000;
  };

  class nv_truehdr_t {
  public:
    bool init(ID3D11Device *converter_device) {
      device = converter_device;
      ready = rust_truehdr_poll(converter.get(), device);
      return ready;
    }

    bool available() const {
      return ready;
    }

    ID3D11Texture2D *convert(ID3D11Texture2D *input, const truehdr_params_t &params) {
      return rust_truehdr_convert(converter.get(), device, input, params.contrast, params.saturation, params.middle_gray, params.peak_brightness);
    }

  private:
    std::unique_ptr<rust_truehdr_t, decltype(&rust_truehdr_free)> converter {rust_truehdr_create(), rust_truehdr_free};
    ID3D11Device *device = nullptr;
    bool ready = false;
  };
}  // namespace platf::dxgi
