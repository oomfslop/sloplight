#pragma once

#include "src/framegen_policy.h"

#include <nlohmann/json_fwd.hpp>

namespace rtsp_stream {
  struct launch_session_t;
}

namespace platf {
  enum class frame_limiter_owner {
    rtsp,
    // Keeps the external Proton hook alive while a launch is handed to an
    // already-running Steam daemon, before the stream owner is established.
    application
  };
  enum class proton_color_mode {
    sdr,
    sdr10,
    hdr
  };

  struct proton_launch_environment_t {
    proton_color_mode color_mode {proton_color_mode::sdr};
    // This is resolved at stream setup, rather than rereading a global HDR
    // state when an external Proton title eventually starts.
    bool wayland_hdr_compatibility {};
  };

  void frame_limiter_streaming_start(
    frame_limiter_owner owner,
    const framegen::stream_start_policy_t &policy,
    proton_launch_environment_t environment
  );
  void frame_limiter_streaming_stop(frame_limiter_owner owner, bool keep_running = false);

  // The app's launch environment for the stream's frame limiter, Proton and HDR. app is {steam_id, cmd,
  // working_dir, frame_generation_enabled, frame_generation_provider, lossless_scaling_framegen}, env
  // [[name, value]]. Returns {status, cmd, working_dir, env: [[name, value]] to set, stream_keys}.
  nlohmann::json prepare_app_environment(const rtsp_stream::launch_session_t &session, const nlohmann::json &app, const nlohmann::json &env);
}  // namespace platf
