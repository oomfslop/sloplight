/**
 * @file src/rust_rtx_hdr.h
 * @brief C ABI of the RTX HDR code in crates/server.
 */
#pragma once

#include "rust.h"

#include <cstdint>

#include <d3d11.h>

extern "C" {
  struct rust_rtx_hdr_t;
  struct rust_truehdr_t;

  struct rust_rtx_hdr_state_t {
    bool enabled;
    bool app_visible;
    int contrast;
    int saturation;
    int middle_gray;
    int peak_brightness;
    float sdr_white_nits;
    rust_str_t source;
    rust_str_t foreground;
  };

  struct rust_rtx_hdr_live_peak_t {
    std::uint32_t generation;  ///< 0 until the first rust_rtx_hdr_update
    int nits;
  };

  // The settings for the app on a display
  rust_rtx_hdr_t *rust_rtx_hdr_create();
  void rust_rtx_hdr_free(rust_rtx_hdr_t *runtime);
  void rust_rtx_hdr_update(rust_rtx_hdr_t *runtime, const RECT *display, rust_rtx_hdr_state_t *state);
  rust_rtx_hdr_live_peak_t rust_rtx_hdr_get_live_peak();

  // The conversion to linear FP16
  rust_truehdr_t *rust_truehdr_create();
  void rust_truehdr_free(rust_truehdr_t *converter);
  // Whether it can convert; else it gets ready in the background
  bool rust_truehdr_poll(rust_truehdr_t *converter, ID3D11Device *device);
  // The converter's texture, null on failure
  ID3D11Texture2D *rust_truehdr_convert(rust_truehdr_t *converter, ID3D11Device *device, ID3D11Texture2D *input, int contrast, int saturation, int middle_gray, int peak_brightness);
}
