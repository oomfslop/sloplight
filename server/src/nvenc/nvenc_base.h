/**
 * @file src/nvenc/nvenc_base.h
 * @brief Declarations for the platform-agnostic interface of the native NVENC encoder.
 */
#pragma once

#include <cstdint>
#include <vector>

struct _SS_HDR_METADATA;

namespace nvenc {

  /**
   * @brief Encoded frame.
   */
  struct nvenc_encoded_frame {
    std::vector<uint8_t> data;
    uint64_t frame_index = 0;
    bool idr = false;
    bool after_ref_frame_invalidation = false;
  };

  class nvenc_base {
  public:
    virtual ~nvenc_base() = default;

    /**
     * @brief Encode the next frame using platform-specific input surface.
     * @param frame_index Frame index that uniquely identifies the frame.
     *        Afterwards serves as parameter for `invalidate_ref_frames()`.
     *        No restrictions on the first frame index, but later frame indexes must be subsequent.
     * @param force_idr Whether to encode frame as forced IDR.
     * @return Encoded frame.
     */
    virtual nvenc_encoded_frame encode_frame(uint64_t frame_index, bool force_idr) = 0;

    /**
     * @brief Perform reference frame invalidation (RFI) procedure.
     * @param first_frame First frame index of the invalidation range.
     * @param last_frame Last frame index of the invalidation range.
     * @return `true` on success, `false` on error.
     *         After error next frame must be encoded with `force_idr = true`.
     */
    virtual bool invalidate_ref_frames(uint64_t first_frame, uint64_t last_frame) = 0;

    /**
     * @brief Reconfigure the live encoder with a new average/max bitrate (no rebuild).
     * @param bitrate_kbps New bitrate in kbps.
     * @return `true` if reconfigured in place; `false` if the caller must rebuild the encoder.
     */
    virtual bool set_bitrate(int bitrate_kbps) = 0;

    /**
     * @brief Replace HDR mastering-display and content-light metadata for subsequent frames.
     * @param metadata Metadata in Sunshine's control-channel units.
     */
    virtual void set_hdr_metadata(const _SS_HDR_METADATA &metadata) = 0;
  };

}  // namespace nvenc
