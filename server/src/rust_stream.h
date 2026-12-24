/**
 * @file src/rust_stream.h
 * @brief The streaming sessions of the server's Rust library.
 */
#pragma once

#include "rust.h"
#include "rust_input.h"
#include "rust_video.h"

extern "C" {
  struct rust_stream_features_t {
    bool truehdr;  ///< RTX HDR was built in
    std::uint32_t flags;  ///< platf::platform_caps
  };

  struct rust_stream_platform_t {
    // The way to a session's input. Its other calls are only valid until close_input_link.
    void *(*open_input_link)();
    void (*close_input_link)(void *link);
    // The context for its input, which outlives it
    void *(*open_input)(void *link);
    void (*publish_touch_port)(void *link, const rust_video_touch_port_t *port);
    // Passes the pending controller messages; send returns whether the message was sent or dropped
    void (*drain_feedback)(void *link, void *context, bool (*send)(void *context, const rust_gamepad_feedback_t *message));

    rust_stream_features_t (*get_features)();
  };

  void rust_stream_init(const rust_stream_platform_t *platform);
  // Runs the RTSP server until shutdown, false if it can't start
  bool rust_rtsp_run();
  // Whether a launch is pending, or a session runs or tears down
  bool rust_stream_has_activity();
  // Ends the sessions and restores the shared state after the servers stopped
  void rust_stream_shut_down();
}
