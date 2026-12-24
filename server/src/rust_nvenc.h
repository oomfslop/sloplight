/**
 * @file src/rust_nvenc.h
 * @brief Declarations for the native NVENC encoder in crates/server.
 */
#pragma once

#include "rust.h"

#include <cstddef>
#include <cstdint>

struct ID3D11Device;
struct ID3D11Texture2D;
struct _SS_HDR_METADATA;

extern "C" {
  struct rust_nvenc_encoder_t;

  struct rust_nvenc_stream_t {
    int width;
    int height;
    int framerate;
    int framerate_num;
    int framerate_den;
    int bitrate_kbps;
    int slices_per_frame;
    int reference_frames;  ///< 0: up to the encoder
    int video_format;
    int colorspace;  ///< video::colorspace_e
    bool full_range;
    bool ten_bit;  ///< P010 or planar 16-bit YUV444 input
    bool yuv444;  ///< AYUV or planar 16-bit YUV444 input
    bool intra_refresh;
    bool efficient;
    rust_str_t desk_client;
  };

  using rust_nvenc_write_frame_t = void (*)(void *context, const std::uint8_t *data, std::size_t length, std::uint64_t index, bool idr, bool after_rfi);

  // One thread at a time uses an encoder
#ifdef _WIN32
  rust_nvenc_encoder_t *rust_nvenc_new(ID3D11Device *device);
  ID3D11Texture2D *rust_nvenc_get_input_texture(rust_nvenc_encoder_t *encoder);
#else
  // The CUDA context and the conversion stream must outlive the encoder
  rust_nvenc_encoder_t *rust_nvenc_new(void *cuda_context, void *conversion_stream);
  std::uint64_t rust_nvenc_get_input_buffer(rust_nvenc_encoder_t *encoder, std::size_t *pitch);
  // False if the driver may still use the encoder's CUDA resources: leak them all
  bool rust_nvenc_close(rust_nvenc_encoder_t *encoder);
#endif
  void rust_nvenc_free(rust_nvenc_encoder_t *encoder);
  // Once. hdr can be null.
  bool rust_nvenc_initialize(rust_nvenc_encoder_t *encoder, const rust_nvenc_stream_t *stream, const _SS_HDR_METADATA *hdr);
  // Without a call of write on failure
  void rust_nvenc_encode(rust_nvenc_encoder_t *encoder, std::uint64_t frame, bool force_idr, void *context, rust_nvenc_write_frame_t write);
  bool rust_nvenc_invalidate(rust_nvenc_encoder_t *encoder, std::uint64_t first, std::uint64_t last);
  bool rust_nvenc_set_bitrate(rust_nvenc_encoder_t *encoder, int bitrate_kbps);
  void rust_nvenc_set_hdr_metadata(rust_nvenc_encoder_t *encoder, const _SS_HDR_METADATA *hdr);
}
