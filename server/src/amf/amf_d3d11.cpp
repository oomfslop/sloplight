/**
 * @file src/amf/amf_d3d11.cpp
 * @brief Forwards the AMF encoder interface to crates/server.
 */

#include "amf_d3d11.h"

#include "src/config.h"
#include "src/rust_amf.h"

namespace amf {

  namespace {
    void append_frame(void *context, const std::uint8_t *data, std::size_t length, std::uint64_t index, bool idr, bool after_rfi) {
      static_cast<std::vector<amf_encoded_frame> *>(context)->push_back({{data, data + length}, index, idr, after_rfi});
    }

    void set_result(amf_encode_result &result, const rust_amf_encode_result_t &encoded) {
      result.input_accepted = encoded.accepted;
      result.fatal = encoded.fatal;
      if (encoded.accepted) {
        result.input_accepted_at = std::chrono::steady_clock::now() - std::chrono::nanoseconds(encoded.since_accepted_ns);
      }
    }
  }  // namespace

  void amf_d3d11::deleter_t::operator()(rust_amf_encoder_t *encoder) const {
    rust_amf_destroy(encoder);
  }

  bool amf_d3d11::create_encoder(const video::config_t &client_config, const video::sunshine_colorspace_t &colorspace, platf::pix_fmt_e buffer_format) {
    const auto &amd = config::video.amd;
    const auto select = [&](const std::optional<int> &h264, const std::optional<int> &hevc, const std::optional<int> &av1) {
      return (client_config.videoFormat == 0 ? h264 : client_config.videoFormat == 1 ? hevc : av1).value_or(-1);
    };
    const rust_amf_settings_t settings {
      .usage = select(amd.amd_usage_h264, amd.amd_usage_hevc, amd.amd_usage_av1),
      .quality_preset = select(amd.amd_quality_h264, amd.amd_quality_hevc, amd.amd_quality_av1),
      .rate_control = select(amd.amd_rc_h264, amd.amd_rc_hevc, amd.amd_rc_av1),
      .preanalysis = amd.amd_preanalysis.value_or(-1),
      .vbaq = amd.amd_vbaq.value_or(-1),
      .coder = amd.amd_coder,
      .enforce_hrd = amd.amd_enforce_hrd.value_or(-1),
      .qvbr_quality_level = amd.amd_qvbr_quality_level.value_or(-1),
      .ltr_frames = amd.amd_ltr_frames,
      .input_queue_size = amd.amd_input_queue_size,
      .smart_access_video = amd.amd_smart_access_video.value_or(-1),
      .low_latency_mode = amd.amd_lowlatency_mode.value_or(-1),
      .high_motion_quality_boost = amd.amd_high_motion_quality_boost.value_or(-1),
      .av1_screen_content = amd.amd_av1_screen_content.value_or(-1),
      .av1_latency_mode = amd.amd_av1_latency_mode.value_or(-1),
      .av1_tiles = amd.amd_av1_tiles,
    };
    const auto framerate = client_config.framerateX100 > 0 ?
                             video::framerateX100_to_rational(client_config.framerateX100) :
                             AVRational {client_config.framerate > 0 ? client_config.framerate : 60, 1};
    const bool ten_bit = colorspace.bit_depth == 10;
    const rust_amf_stream_t stream {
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
      .ten_bit = ten_bit,
      .p010 = buffer_format == platf::pix_fmt_e::p010 || (buffer_format != platf::pix_fmt_e::nv12 && ten_bit),
      .intra_refresh = client_config.enableIntraRefresh == 1,
      .vrr_low_latency = client_config.vrr_low_latency,
    };
    encoder.reset(rust_amf_create(device, &stream, &settings, &initialization_failure));
    return encoder != nullptr;
  }

  amf_encode_result amf_d3d11::encode_frame(uint64_t frame_index, bool force_idr) {
    amf_encode_result result;
    set_result(result, rust_amf_encode(encoder.get(), frame_index, force_idr, &result.frames, append_frame));
    return result;
  }

  amf_encode_result amf_d3d11::drain_output(std::chrono::milliseconds timeout) {
    amf_encode_result result;
    set_result(result, rust_amf_drain_output(encoder.get(), static_cast<std::uint32_t>(timeout.count()), &result.frames, append_frame));
    return result;
  }

  bool amf_d3d11::has_output_due() {
    return rust_amf_has_output_due(encoder.get());
  }

  bool amf_d3d11::has_completed_output() {
    return rust_amf_has_completed_output(encoder.get());
  }

  bool amf_d3d11::has_retained_preanalysis_tail() {
    return rust_amf_has_retained_tail(encoder.get());
  }

  bool amf_d3d11::begin_drain() {
    return rust_amf_begin_drain(encoder.get());
  }

  bool amf_d3d11::invalidate_ref_frames(uint64_t first_frame, uint64_t last_frame) {
    return rust_amf_invalidate(encoder.get(), first_frame, last_frame);
  }

  bool amf_d3d11::set_bitrate(int bitrate_kbps) {
    return rust_amf_set_bitrate(encoder.get(), bitrate_kbps);
  }

  bool amf_d3d11::set_hdr_metadata(const std::optional<amf_hdr_metadata> &metadata) {
    return rust_amf_set_hdr_metadata(encoder.get(), metadata ? &*metadata : nullptr);
  }

  ID3D11Texture2D *amf_d3d11::get_input_texture() {
    return rust_amf_get_input_texture(encoder.get());
  }

  ID3D11Texture2D *amf_d3d11::acquire_input_texture_for_render() {
    return rust_amf_acquire_input(encoder.get());
  }

  void amf_d3d11::cancel_input_texture_for_render() {
    rust_amf_cancel_input(encoder.get());
  }

}  // namespace amf
