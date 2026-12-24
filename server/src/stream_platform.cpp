/**
 * @file src/stream_platform.cpp
 * @brief The capture and the platform behind the Rust streaming sessions.
 */
// standard includes
#include <chrono>
#include <cstring>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

// local includes
#include "globals.h"
#include "input.h"
#include "platform/common.h"
#include "rust_stream.h"
#include "rust_video.h"
#include "stream_platform.h"
#include "thread_safe.h"
#include "video.h"
#ifdef _WIN32
  #include "platform/windows/misc.h"
#elif defined(__linux__)
  #include "rust_linux_capture.h"
#endif

namespace stream {
  namespace {
    struct capture_t {
      safe::mail_t mail = std::make_shared<safe::mail_raw_t>();
      safe::mail_raw_t::event_t<bool> shutdown = mail->event<bool>(mail::shutdown);
      safe::mail_raw_t::event_t<bool> idr = mail->event<bool>(mail::idr);
      safe::mail_raw_t::event_t<std::pair<int64_t, int64_t>> invalidate_ref_frames = mail->event<std::pair<int64_t, int64_t>>(mail::invalidate_ref_frames);
      safe::mail_raw_t::event_t<int> bitrate = mail->event<int>(mail::dynamic_bitrate);
      safe::mail_raw_t::event_t<std::pair<int, int>> resize = mail->event<std::pair<int, int>>(mail::desk_resize);
      safe::mail_raw_t::event_t<video::hdr_info_t> hdr = mail->event<video::hdr_info_t>(mail::hdr);
      platf::feedback_queue_t feedback = mail->queue<platf::gamepad_feedback_msg_t>(mail::gamepad_feedback, platf::GAMEPAD_FEEDBACK_QUEUE_CAPACITY, false);
    };

    using frames_t = safe::mail_raw_t::queue_t<video::packet_t>;

    capture_t &to_capture(void *capture) {
      return *static_cast<capture_t *>(capture);
    }

    void run_capture(void *capture, const rust_capture_config_t *raw, std::uintptr_t channel) {
      video::config_t config {
        .width = raw->width,
        .height = raw->height,
        .framerate = raw->framerate,
        .framerateX100 = raw->framerate_x100,
        .bitrate = raw->bitrate,
        .slicesPerFrame = raw->slices_per_frame,
        .numRefFrames = raw->num_ref_frames,
        .encoderCscMode = raw->encoder_csc_mode,
        .videoFormat = raw->video_format,
        .dynamicRange = raw->dynamic_range,
        .prefer_sdr_10bit = raw->prefer_sdr_10bit,
        .force_sdr = raw->force_sdr,
        .rtx_hdr_active = raw->rtx_hdr_active,
        .rtx_hdr_peak_nits = raw->rtx_hdr_peak_nits,
        .chromaSamplingType = raw->chroma_sampling_type,
        .enableIntraRefresh = raw->enable_intra_refresh,
        .encodingFramerate = raw->encoding_framerate,
        .input_only = raw->input_only,
        .capture_source = static_cast<video::capture_source_e>(raw->capture_source),
        .hide_cursor = raw->hide_cursor,
        .desk_client = {raw->desk_client.data, raw->desk_client.length},
        .efficient = raw->efficient,
        .quiet_idle = raw->quiet_idle,
        .vrr_low_latency = raw->vrr_low_latency,
        .client_requested_bitrate = raw->client_requested_bitrate,
        .packetsize = raw->packet_size,
        .pyrowave_framing = raw->pyrowave_length_prefixed ? pyrowave::policy::framing_e::length_prefixed : pyrowave::policy::framing_e::records,
        .pyrowave_min_parity_shards = raw->pyrowave_min_parity_shards,
        .pyrowave_peer_link_bps = raw->pyrowave_peer_link_bps,
        .pyrowave_peer_pace_bps = raw->pyrowave_peer_pace_bps,
      };
      if (raw->capture_output.length > 0) {
        config.capture_output.emplace(raw->capture_output.data, raw->capture_output.length);
      }
      video::capture(to_capture(capture).mail, std::move(config), reinterpret_cast<void *>(channel));
    }

    bool take_hdr_mode(void *capture, bool *enabled, std::uint8_t *metadata) {
      auto &hdr = to_capture(capture).hdr;
      if (!hdr->peek()) {
        return false;
      }
      const auto info = hdr->pop();
      if (!info) {
        return false;
      }
      *enabled = info->enabled;
      static_assert(sizeof(info->metadata) == 26);
      std::memcpy(metadata, &info->metadata, sizeof(info->metadata));
      return true;
    }

    void drain_feedback(void *capture, void *context, bool (*send)(void *context, const rust_gamepad_feedback_t *message)) {
      // A retiring controller discards its queued output from another thread without waking
      // consumers, so peeking and then popping could wait forever on an item that is gone
      while (auto message = to_capture(capture).feedback->try_pop()) {
        const rust_gamepad_feedback_t raw {
          .type = static_cast<int>(message->type),
          .controller = message->id,
          .from_vigem = message->from_vigem,
          .speaker_epoch = nullptr,
          .data = reinterpret_cast<const std::uint8_t *>(&message->data),
          .length = sizeof(message->data),
        };
        if (message->type == platf::gamepad_feedback_e::speaker_pcm) {
          (void) controller_speaker_pcm::enqueue_if_current(message->speaker_epoch, message->data.speaker.generation, [&] {
            return send(context, &raw) ? 0 : -1;
          });
        } else {
          (void) send(context, &raw);
        }
      }
    }

    void run_frames(void *frames, void *context, bool (*send)(void *context, std::uintptr_t channel, const rust_video_frame_t *frame)) {
      auto &packets = *static_cast<frames_t *>(frames);
      const auto to_ns = [](std::optional<std::chrono::steady_clock::time_point> time) -> std::int64_t {
        return time ? std::chrono::duration_cast<std::chrono::nanoseconds>(time->time_since_epoch()).count() : 0;
      };
      std::vector<rust_video_replacement_t> replacements;
      while (auto packet = packets->pop()) {
        replacements.clear();
        if (packet->is_idr() && packet->replacements) {
          for (const auto &replacement : *packet->replacements) {
            replacements.push_back({{replacement.old.data(), replacement.old.size()}, {replacement._new.data(), replacement._new.size()}});
          }
        }
        const rust_video_frame_t frame {
          .data = packet->data(),
          .length = packet->data_size(),
          .replacements = replacements.data(),
          .replacement_count = replacements.size(),
          .index = packet->frame_index(),
          .idr = packet->is_idr(),
          .after_ref_frame_invalidation = packet->after_ref_frame_invalidation,
          .pyrowave_critical_bytes = packet->pyrowave_critical_bytes,
          .pyrowave_detail_fec_percentage = packet->pyrowave_detail_fec_percentage,
          .pyrowave_frame_wire_budget = packet->pyrowave_frame_wire_budget,
          .now = to_ns(std::chrono::steady_clock::now()),
          .enqueued = to_ns(packet->packet_enqueue_timestamp),
          .captured = to_ns(packet->frame_timestamp),
          .processed = to_ns(packet->host_processing_timestamp),
        };
        if (!send(context, reinterpret_cast<std::uintptr_t>(packet->channel_data), &frame)) {
          break;
        }
      }
    }

    void *watch_cursor(void *context, void (*on_change)(void *context, const rust_host_cursor_t *cursor)) {
      return platf::watch_host_cursor([=](platf::host_cursor_t cursor) {
               const rust_host_cursor_t raw {cursor.visible, cursor.x, cursor.y, cursor.display_width, cursor.display_height, cursor.image_id, cursor.system_cursor, cursor.hot_x, cursor.hot_y, cursor.width, cursor.height, cursor.bgra.data(), cursor.bgra.size()};
               on_change(context, &raw);
             })
        .release();
    }

    const rust_stream_platform_t platform {
      .open_capture = []() -> void * {
        return new capture_t;
      },
      .close_capture = [](void *capture) {
        delete static_cast<capture_t *>(capture);
      },
      .open_input = [](void *capture) {
        return input::open_context(to_capture(capture).mail);
      },
      .run_capture = run_capture,
      .shut_down_capture = [](void *capture) {
        to_capture(capture).shutdown->raise(true);
      },
      .request_idr = [](void *capture) {
        to_capture(capture).idr->raise(true);
      },
      .invalidate_ref_frames = [](void *capture, std::int64_t first, std::int64_t last) {
        to_capture(capture).invalidate_ref_frames->raise(std::make_pair(first, last));
      },
      .set_bitrate = [](void *capture, int kbps) {
        to_capture(capture).bitrate->raise(kbps);
      },
      .resize = [](void *capture, int width, int height) {
        to_capture(capture).resize->raise(std::make_pair(width, height));
      },
      .take_hdr_mode = take_hdr_mode,
      .drain_feedback = drain_feedback,
      .open_frames = []() -> void * {
        auto frames = mail::man->queue<video::packet_t>(mail::video_packets);
        frames->reset();
        return new frames_t {std::move(frames)};
      },
      .close_frames = [](void *frames) {
        delete static_cast<frames_t *>(frames);
      },
      .run_frames = run_frames,
      .stop_frames = [](void *frames) {
        (*static_cast<frames_t *>(frames))->stop();
      },
      .get_video_caps = []() -> rust_video_caps_t {
        const auto modes = rust_video_get_modes();
        return {
          .hevc_mode = modes.hevc,
          .av1_mode = modes.av1,
          .pyrowave_mode = modes.pyrowave,
          .ref_frame_invalidation = modes.invalidates_references,
#ifdef SUNSHINE_ENABLE_NV_TRUEHDR
          .truehdr = true,
#else
          .truehdr = false,
#endif
          .features = platf::get_capabilities() | platf::platform_caps::client_key_repeat,
        };
      },
      .add_cursor_hide_request = rust_video_add_cursor_hide_request,
      .watch_cursor = watch_cursor,
      .unwatch_cursor = [](void *watcher) {
        delete static_cast<platf::deinit_t *>(watcher);
      },
      .set_thread_priority = [](bool critical) {
        platf::adjust_thread_priority(critical ? platf::thread_priority_e::critical : platf::thread_priority_e::high);
      },
#ifdef _WIN32
      .get_adapter_name = [](void *context, rust_write_bytes_t write) {
        const auto name = platf::get_capture_adapter_name();
        write(context, reinterpret_cast<const std::uint8_t *>(name.data()), name.size());
      },
      .prepare_streaming = platf::streaming_will_start,
      .finish_streaming = platf::streaming_will_stop,
#elif defined(__linux__)
      .trace_timing = rust_linux_timing_trace_write,
#endif
    };
  }  // namespace

  void init() {
    rust_stream_init(&platform);
  }
}  // namespace stream
