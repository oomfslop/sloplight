/**
 * @file src/nvenc/nvenc_encoder.cpp
 * @brief Forwards the native NVENC encoder interface to crates/server.
 */
#if defined(_WIN32) || (defined(__linux__) && defined(SUNSHINE_BUILD_CUDA))

  #include "nvenc_encoder.h"

namespace nvenc {

  void nvenc_encoder::deleter_t::operator()(rust_nvenc_encoder_t *encoder) const {
    rust_nvenc_free(encoder);
  }

  bool nvenc_encoder::create_encoder(const video::config_t &client_config, const video::sunshine_colorspace_t &colorspace, platf::pix_fmt_e buffer_format, const _SS_HDR_METADATA *initial_hdr_metadata) {
    using enum platf::pix_fmt_e;
    const auto framerate = client_config.framerateX100 > 0 ?
                             video::framerateX100_to_rational(client_config.framerateX100) :
                             AVRational {client_config.framerate, 1};
    const rust_nvenc_stream_t stream {
      .width = client_config.width,
      .height = client_config.height,
      .framerate = client_config.framerate,
      .framerate_num = framerate.num,
      .framerate_den = framerate.den,
      .bitrate_kbps = client_config.bitrate,
      .slices_per_frame = client_config.slicesPerFrame,
      .reference_frames = client_config.numRefFrames,
      .video_format = client_config.videoFormat,
      .colorspace = static_cast<int>(colorspace.colorspace),
      .full_range = colorspace.full_range,
      .ten_bit = buffer_format == p010 || buffer_format == yuv444p16,
      .yuv444 = buffer_format == ayuv || buffer_format == yuv444p16,
      .intra_refresh = client_config.enableIntraRefresh == 1,
      .efficient = client_config.efficient,
      .desk_client = {client_config.desk_client.data(), client_config.desk_client.size()},
    };
    return rust_nvenc_initialize(encoder.get(), &stream, initial_hdr_metadata);
  }

  nvenc_encoded_frame nvenc_encoder::encode_frame(uint64_t frame_index, bool force_idr) {
    nvenc_encoded_frame frame;
    rust_nvenc_encode(encoder.get(), frame_index, force_idr, &frame, [](void *context, const std::uint8_t *data, std::size_t length, std::uint64_t index, bool idr, bool after_rfi) {
      *static_cast<nvenc_encoded_frame *>(context) = {{data, data + length}, index, idr, after_rfi};
    });
    return frame;
  }

  bool nvenc_encoder::invalidate_ref_frames(uint64_t first_frame, uint64_t last_frame) {
    return rust_nvenc_invalidate(encoder.get(), first_frame, last_frame);
  }

  bool nvenc_encoder::set_bitrate(int bitrate_kbps) {
    return rust_nvenc_set_bitrate(encoder.get(), bitrate_kbps);
  }

  void nvenc_encoder::set_hdr_metadata(const _SS_HDR_METADATA &metadata) {
    rust_nvenc_set_hdr_metadata(encoder.get(), &metadata);
  }

}  // namespace nvenc
#endif
