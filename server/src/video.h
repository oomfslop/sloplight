/**
 * @file src/video.h
 * @brief Declarations for video.
 */
#pragma once

// local includes
#include "input.h"
#include "platform/common.h"
#include "pyrowave_policy.h"
#include "thread_safe.h"
#include "video_colorspace.h"

// standard includes
#include <array>
#include <atomic>
#include <optional>
#include <numeric>
#include <string>

extern "C" {
#include <libavcodec/avcodec.h>
}

namespace video {
  /* Encoding configuration requested by remote client */
  struct config_t {
    int width;  // Video width in pixels
    int height;  // Video height in pixels
    int framerate;  // Requested framerate, used in individual frame bitrate budget calculation
    int framerateX100;  // Optional field for streaming at NTSC or similar rates e.g. 59.94 = 5994
    int bitrate;  // Video bitrate in kilobits (1000 bits) for requested framerate
    int slicesPerFrame;  // Number of slices per frame
    int numRefFrames;  // Max number of reference frames

    /* Requested color range and SDR encoding colorspace, HDR encoding colorspace is always BT.2020+ST2084
       Color range (encoderCscMode & 0x1) : 0 - limited, 1 - full
       SDR encoding colorspace (encoderCscMode >> 1) : 0 - BT.601, 1 - BT.709, 2 - BT.2020 */
    int encoderCscMode;

    int videoFormat;  // 0 - H.264, 1 - HEVC, 2 - AV1, 3 - PyroWave

    /* Encoding color depth (bit depth): 0 - 8-bit, 1 - 10-bit
       HDR encoding activates when color depth is higher than 8-bit and the display which is being captured is operating in HDR mode */
    int dynamicRange;

    // Set when we bumped dynamicRange to 10-bit for SDR-only encoding (prefer_10bit_sdr)
    bool prefer_sdr_10bit;

    // Force SDR colorspace/signaling independently of negotiated encoder bit depth.
    bool force_sdr = false;

    // Stream-scoped TrueHDR-capable pipeline enable. Runtime foreground-window
    // checks can still bypass per-frame conversion while this remains true, which
    // keeps capture and encoder format stable across desktop/app focus changes.
    bool rtx_hdr_active = false;

    int chromaSamplingType;  // 0 - 4:2:0, 1 - 4:4:4

    int enableIntraRefresh;  // 0 - disabled, 1 - enabled

    // Desk session (the client's uuid): the atlas is captured, but pointer
    // input belongs on the desk, where the windows are (same size).
    std::string desk_client;
    // A quality ceiling: still areas are not refined further than the eye can
    // tell, the bits a slow link lacks (no encode time added).
    bool efficient = false;
    // Opt into the smallest supported host-side queues for a launch-qualified VRR
    // session. This remains false for clients that do not negotiate the mode.
    bool vrr_low_latency = false;
    // Set on a shared capture's config only: some live consumer of that capture
    // is PyroWave, which pins and reads each capture image's own texture and
    // keyed mutex, so the capture must give every image a stable copy.
    bool shared_capture_pyrowave = false;
  };

  void free_frame(AVFrame *frame);
  void free_buffer(AVBufferRef *ref);

  using avcodec_frame_t = util::safe_ptr<AVFrame, free_frame>;
  using avcodec_buffer_t = util::safe_ptr<AVBufferRef, free_buffer>;

  // Several NTSC standard refresh rates are hardcoded here, because their
  // true rate requires a denominator of 1001. ffmpeg's av_d2q() would assume it could
  // reduce 29.97 to 2997/100 but this would be slightly wrong. We also include
  // support for 23.976 film in case someone wants to stream a film at the perfect
  // framerate.
  inline AVRational framerateX100_to_rational(const int framerateX100) {
    if (framerateX100 % 2997 == 0) {
      return {(framerateX100 / 2997) * 30000, 1001};
    }
    if (framerateX100 == 2397 || framerateX100 == 2398) {
      return {24000, 1001};
    }
    const int divisor = std::gcd(framerateX100, 100);
    return {framerateX100 / divisor, 100 / divisor};
  }
}  // namespace video
