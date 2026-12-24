/**
 * @file src/rust_stream.h
 * @brief The streaming sessions of the server's Rust library.
 */
#pragma once

#include "rust.h"
#include "rust_input.h"
#include "rust_video.h"

extern "C" {
  // video::config_t
  struct rust_capture_config_t {
    int width;
    int height;
    int framerate;
    int encoding_framerate;
    int framerate_x100;
    int bitrate;
    int client_requested_bitrate;
    int slices_per_frame;
    int num_ref_frames;
    int encoder_csc_mode;
    int video_format;
    int dynamic_range;
    int chroma_sampling_type;
    int enable_intra_refresh;
    int rtx_hdr_peak_nits;
    int packet_size;
    std::size_t pyrowave_min_parity_shards;
    std::uint64_t pyrowave_peer_link_bps;
    std::uint64_t pyrowave_peer_pace_bps;
    rust_str_t capture_output;  ///< empty without one
    rust_str_t desk_client;
    std::uint8_t capture_source;  ///< video::capture_source_e
    bool pyrowave_length_prefixed;
    bool prefer_sdr_10bit;
    bool force_sdr;
    bool rtx_hdr_active;
    bool input_only;
    bool hide_cursor;
    bool efficient;
    bool quiet_idle;
    bool vrr_low_latency;
  };

  // Times are on the steady clock in nanoseconds, 0 if unknown
  struct rust_video_frame_t {
    const std::uint8_t *data;
    std::size_t length;
    const rust_video_replacement_t *replacements;  ///< applied to IDR frames
    std::size_t replacement_count;
    std::int64_t index;
    bool idr;
    bool after_ref_frame_invalidation;
    std::size_t pyrowave_critical_bytes;
    int pyrowave_detail_fec_percentage;
    std::size_t pyrowave_frame_wire_budget;
    std::int64_t now;
    std::int64_t enqueued;
    std::int64_t captured;
    std::int64_t processed;
  };

  struct rust_video_caps_t {
    int hevc_mode;
    int av1_mode;
    int pyrowave_mode;
    bool ref_frame_invalidation;
    bool truehdr;  ///< RTX HDR was built in
    std::uint32_t features;  ///< platf::platform_caps
  };

  // platf::host_cursor_t
  struct rust_host_cursor_t {
    bool visible;
    int x;
    int y;
    int display_width;
    int display_height;
    std::uint64_t image_id;
    int system_cursor;
    int hot_x;
    int hot_y;
    int width;
    int height;
    const std::uint8_t *bgra;
    std::size_t length;
  };

  struct rust_stream_platform_t {
    // The capture of one session. Its other calls are only valid until close_capture.
    void *(*open_capture)();
    void (*close_capture)(void *capture);
    // The context for its input, which outlives it
    void *(*open_input)(void *capture);
    // Sends the video to the channel until shut down
    void (*run_capture)(void *capture, const rust_capture_config_t *config, std::uintptr_t channel);
    void (*shut_down_capture)(void *capture);
    void (*request_idr)(void *capture);
    void (*invalidate_ref_frames)(void *capture, std::int64_t first, std::int64_t last);
    void (*set_bitrate)(void *capture, int kbps);
    void (*resize)(void *capture, int width, int height);
    // Writes an SS_HDR_METADATA; false without a new HDR mode
    bool (*take_hdr_mode)(void *capture, bool *enabled, std::uint8_t *metadata);
    // Passes the pending controller messages; send returns whether the message was sent or dropped
    void (*drain_feedback)(void *capture, void *context, bool (*send)(void *context, const rust_gamepad_feedback_t *message));

    // The queue of all the captures' frames
    void *(*open_frames)();
    void (*close_frames)(void *frames);
    // Passes the frames until stopped or send returns false
    void (*run_frames)(void *frames, void *context, bool (*send)(void *context, std::uintptr_t channel, const rust_video_frame_t *frame));
    void (*stop_frames)(void *frames);

    rust_video_caps_t (*get_video_caps)();
    void (*add_cursor_hide_request)(int delta);
    // Calls on_change on another thread until unwatch_cursor; null where the cursor can't be watched
    void *(*watch_cursor)(void *context, void (*on_change)(void *context, const rust_host_cursor_t *cursor));
    void (*unwatch_cursor)(void *watcher);
    void (*set_thread_priority)(bool critical);  ///< high otherwise
#ifdef _WIN32
    void (*get_adapter_name)(void *context, rust_write_bytes_t write);
    void (*prepare_streaming)();
    void (*finish_streaming)();
#elif defined(__linux__)
    void (*trace_timing)(const char *record, std::size_t length);
#endif
  };

  void rust_stream_init(const rust_stream_platform_t *platform);
  // Runs the RTSP server until shutdown, false if it can't start
  bool rust_rtsp_run();
  // Whether a launch is pending, or a session runs or tears down
  bool rust_stream_has_activity();
  // Ends the sessions and restores the shared state after the servers stopped
  void rust_stream_shut_down();
#ifdef _WIN32
  // The stream lifecycle gate, which starts, resumes and the end of teardowns take
  bool rust_stream_try_lock_lifecycle();
  void rust_stream_unlock_lifecycle();
  // Like rust_stream_has_activity, or whether displays are being restored after one
  bool rust_stream_is_busy();
#endif
}
