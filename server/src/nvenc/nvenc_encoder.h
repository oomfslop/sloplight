/**
 * @file src/nvenc/nvenc_encoder.h
 * @brief Declarations for the native NVENC encoder, implemented in crates/server.
 */
#pragma once

#include "nvenc_base.h"
#include "src/platform/common.h"
#include "src/rust_nvenc.h"
#include "src/video.h"

#include <memory>

namespace nvenc {

  class nvenc_encoder final: public nvenc_base {
  public:
    /**
     * @param encoder From rust_nvenc_new(), owned from here on.
     */
    explicit nvenc_encoder(rust_nvenc_encoder_t *encoder):
        encoder(encoder) {
    }

    /**
     * @brief Create the encoder, once.
     * @param initial_hdr_metadata Can be null.
     * @return `true` on success, `false` on error
     */
    bool create_encoder(const video::config_t &client_config, const video::sunshine_colorspace_t &colorspace, platf::pix_fmt_e buffer_format, const _SS_HDR_METADATA *initial_hdr_metadata);

    nvenc_encoded_frame encode_frame(uint64_t frame_index, bool force_idr) override;
    bool invalidate_ref_frames(uint64_t first_frame, uint64_t last_frame) override;
    bool set_bitrate(int bitrate_kbps) override;
    void set_hdr_metadata(const _SS_HDR_METADATA &metadata) override;

    rust_nvenc_encoder_t *get() const {
      return encoder.get();
    }

  private:
    struct deleter_t {
      void operator()(rust_nvenc_encoder_t *encoder) const;
    };

    std::unique_ptr<rust_nvenc_encoder_t, deleter_t> encoder;
  };

}  // namespace nvenc
