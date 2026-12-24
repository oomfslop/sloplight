/**
 * @file src/amf/amf_d3d11.h
 * @brief Declarations for AMF D3D11 encoder.
 */
#pragma once

#include "amf_encoder.h"

#include <d3d11.h>
#include <memory>

struct rust_amf_encoder_t;

namespace amf {

  /**
   * @brief AMF encoder using D3D11 for texture input, implemented in crates/server.
   */
  class amf_d3d11: public amf_encoder {
  public:
    lifecycle::initialization_failure_e initialization_failure = lifecycle::initialization_failure_e::device_or_capture;

    explicit amf_d3d11(ID3D11Device *d3d_device):
        device(d3d_device) {
    }

    bool create_encoder(const video::config_t &client_config, const video::sunshine_colorspace_t &colorspace, platf::pix_fmt_e buffer_format) override;
    amf_encode_result encode_frame(uint64_t frame_index, bool force_idr) override;
    amf_encode_result drain_output(std::chrono::milliseconds timeout) override;
    bool has_output_due() override;
    bool has_completed_output() override;
    bool has_retained_preanalysis_tail() override;
    bool begin_drain() override;
    bool invalidate_ref_frames(uint64_t first_frame, uint64_t last_frame) override;
    bool set_bitrate(int bitrate_kbps) override;
    bool set_hdr_metadata(const std::optional<amf_hdr_metadata> &metadata) override;

    ID3D11Texture2D *get_input_texture();
    ID3D11Texture2D *acquire_input_texture_for_render();
    void cancel_input_texture_for_render();

    rust_amf_encoder_t *get() const {
      return encoder.get();
    }

  private:
    struct deleter_t {
      void operator()(rust_amf_encoder_t *encoder) const;
    };

    ID3D11Device *device;
    std::unique_ptr<rust_amf_encoder_t, deleter_t> encoder;
  };

}  // namespace amf
