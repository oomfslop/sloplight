#include <moonlight-common-c/src/ControllerHaptics.h>
#include <moonlight-common-c/src/HostCursor.h>
/**
 * @file src/stream.cpp
 * @brief Definitions for the streaming protocols.
 */

// standard includes
#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <fstream>
#include <future>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <queue>
#include <span>
#include <sstream>
#include <stdexcept>
#include <system_error>
#include <thread>
#include <type_traits>
#include <unordered_map>

// lib includes
#include <boost/algorithm/string/predicate.hpp>
#include <boost/endian/arithmetic.hpp>

// moonlight-common-c uses C11 atomics; in C++ this header pulls in <atomic>, which can't be included with C linkage
#include <stdatomic.h>

extern "C" {
  // clang-format off
#include <moonlight-common-c/src/Limelight-internal.h>
  // clang-format on
}

// local includes
#include "config.h"
#include "deferred_stream_start_policy.h"
#include "display_helper_integration.h"
#include "globals.h"
#include "hardware_metrics_session.h"
#include "host_stats.h"
#include "haptics_gain.h"
#include "input.h"
#include "logging.h"
#include "network.h"
#include "nvhttp.h"
#include "host_stream_control.h"
#include "platform/common.h"
#include "process.h"
#include "pyrowave_protocol.h"
#include "remote_display_topology.h"
#include "rtsp.h"
#include "rtsp_pending_policy.h"
#include "rust.h"
#include "send_result_observation.h"
#include "session_history.h"
#include "steam_controller_protocol.h"
#include "stream.h"
#include "app_desk.h"
#include "keyboard_language.h"
#include "stream_broadcast_runtime.h"
#include "sync.h"
#include "system_tray.h"
#include "thread_safe.h"
#include "utility.h"
#include "uuid.h"
#ifdef _WIN32
  #include "platform/windows/frame_limiter.h"
  #include "platform/windows/display.h"
  #include "platform/windows/ipc/misc_utils.h"
  #include "platform/windows/misc.h"
  #include "platform/windows/present_timing.h"
  #include "platform/windows/virtual_display.h"
  #include "platform/windows/virtual_display_cleanup.h"
#elif defined(__linux__)
  #include "platform/linux/frame_limiter.h"
  #include "platform/linux/misc.h"
  #include "platform/linux/routed_link.h"
  #include "drm_timing_trace.h"
  #include "platform/linux/private_display.h"
  #include "platform/linux/wayland_hdr_compatibility.h"
  #include "src/platform/linux/display_backend.h"
#endif

#define IDX_RUMBLE_DATA 0
#define IDX_HDR_MODE 1
#define IDX_RUMBLE_TRIGGER_DATA 2
#define IDX_SET_MOTION_EVENT 3
#define IDX_SET_RGB_LED 4
#define IDX_SET_ADAPTIVE_TRIGGERS 5
#define IDX_STEAM_HAPTIC 6
#define IDX_STEAM_SETTINGS 7

static const short packetTypes[] = {
  0x010b,  // Rumble data
  0x010e,  // HDR mode
  0x5500,  // Rumble triggers (Sunshine protocol extension)
  0x5501,  // Set motion event (Sunshine protocol extension)
  0x5502,  // Set RGB LED (Sunshine protocol extension)
  0x5503,  // Set Adaptive triggers (Sunshine protocol extension)
  STEAM_HAPTIC_PACKET_TYPE,  // 0x5504: Steam Controller haptic report (Vibeshine protocol extension)
  STEAM_SETTINGS_PACKET_TYPE,  // 0x5505: Steam Controller settings write (Vibeshine protocol extension)
};

namespace asio = boost::asio;
namespace sys = boost::system;

using asio::ip::udp;

using namespace std::literals;

namespace stream {
  namespace {
    std::string current_server_version() {
      std::string version = PROJECT_VERSION;
#ifdef PROJECT_VERSION_PRERELEASE
      if (std::string_view(PROJECT_VERSION_PRERELEASE).size() > 0) {
        version += ' ';
        version += PROJECT_VERSION_PRERELEASE;
      }
#endif
      return version;
    }

    template<typename T>
    void saturating_add_relaxed(std::atomic<T> &target, T delta) {
      static_assert(std::is_integral_v<T>, "saturating_add_relaxed requires integral atomics");

      auto current = target.load(std::memory_order_relaxed);
      while (true) {
        T next {};
        if constexpr (std::is_unsigned_v<T>) {
          next = current > std::numeric_limits<T>::max() - delta ? std::numeric_limits<T>::max() : static_cast<T>(current + delta);
        } else {
          if (delta > 0 && current > std::numeric_limits<T>::max() - delta) {
            next = std::numeric_limits<T>::max();
          } else if (delta < 0 && current < std::numeric_limits<T>::lowest() - delta) {
            next = std::numeric_limits<T>::lowest();
          } else {
            next = static_cast<T>(current + delta);
          }
        }

        if (target.compare_exchange_weak(current, next, std::memory_order_relaxed, std::memory_order_relaxed)) {
          return;
        }
      }
    }

    class join_deadline_t {
    public:
      explicit join_deadline_t(std::shared_ptr<std::atomic<const char *>> hung_stage):
          hung_stage_ {std::move(hung_stage)} {
        try {
          worker_ = std::jthread([this](std::stop_token) {
            run();
          });
        } catch (const std::system_error &e) {
          // Teardown must continue even when the system cannot allocate a
          // diagnostic worker; otherwise the original session threads would
          // remain joinable while this exception unwinds.
          BOOST_LOG(error) << "Unable to create the session join deadline watchdog: " << e.what();
        }
      }

      join_deadline_t(const join_deadline_t &) = delete;
      join_deadline_t &operator=(const join_deadline_t &) = delete;

      ~join_deadline_t() {
        complete();
      }

      void complete() {
        {
          std::lock_guard lock {mutex_};
          if (state_ != state_e::firing) {
            state_ = state_e::completed;
          }
          cv_.notify_one();
        }

        // join() is always called by session cleanup, never by this worker.
        // This keeps the watchdog from outliving the stage storage or runtime.
        if (worker_.joinable()) {
          worker_.join();
        }
      }

    private:
      enum class state_e {
        armed,
        completed,
        firing,
      };

      void run() {
        std::unique_lock lock {mutex_};
        constexpr auto kJoinDeadline = std::chrono::seconds(10);
        if (cv_.wait_until(lock, std::chrono::steady_clock::now() + kJoinDeadline, [this] {
              return state_ != state_e::armed;
            })) {
          return;
        }

        // Completion and timeout are mutually exclusive under mutex_, so a
        // successful join cannot leave a stale watchdog that traps later.
        state_ = state_e::firing;
        lock.unlock();
        BOOST_LOG(fatal) << "Hang detected! Session failed to terminate in 10 seconds. Stuck waiting for: "sv
                         << hung_stage_->load();
        lifetime::debug_trap();
      }

      std::shared_ptr<std::atomic<const char *>> hung_stage_;
      std::mutex mutex_;
      std::condition_variable cv_;
      state_e state_ {state_e::armed};
      std::jthread worker_;
    };
  }  // namespace

#ifdef _WIN32
  namespace {
    std::atomic_uint64_t g_paused_display_cleanup_generation {0};

    void schedule_paused_display_cleanup(
      std::chrono::seconds timeout,
      std::string reason,
      bool enforce_display_restore,
      std::optional<std::array<std::uint8_t, 16>> virtual_display_guid_bytes = std::nullopt
    ) {
      const auto generation = g_paused_display_cleanup_generation.fetch_add(1, std::memory_order_acq_rel) + 1;
      const auto ticket = host_stream_control::request_ticket();
      std::thread([timeout, generation, ticket, reason = std::move(reason), enforce_display_restore, virtual_display_guid_bytes]() {
        std::this_thread::sleep_for(timeout);
        host_stream_control::start_guard_t activity {ticket};
        if (!activity) return;
        session::cleanup_reservation_t cleanup_reservation;
        std::unique_lock<std::mutex> lifecycle_lock(nvhttp::stream_lifecycle_mutex());

        if (g_paused_display_cleanup_generation.load(std::memory_order_acquire) != generation) {
          return;
        }

        if (session::has_shared_runtime_owner()) {
          return;
        }

        if (proc::proc.current_app_id() <= 0) {
          return;
        }

        BOOST_LOG(info) << "Display cleanup: paused stream timeout reached; removing virtual display(s) (reason="
                        << reason << ").";
        const auto cleanup = platf::virtual_display_cleanup::run(
          "paused_session_timeout",
          enforce_display_restore,
          platf::virtual_display_cleanup::revert_order_t::remove_before_restore,
          true,
          virtual_display_guid_bytes,
          platf::virtual_display_cleanup::idle_stream_cleanup_recovery_policy()
        );
        if (cleanup.helper_revert_dispatched) {
          display_helper_integration::stop_watchdog();
        }
      }).detach();
    }
  }  // namespace
#endif

  void cancel_paused_display_cleanup() {
#ifdef _WIN32
    g_paused_display_cleanup_generation.fetch_add(1, std::memory_order_acq_rel);
    display_helper_integration::cancel_final_restore_display_removal();
#elif defined(__linux__)
    platf::linux_display::backend().cancel_scheduled_revert();
#endif
  }

#pragma pack(push, 1)

  struct control_header_v2 {
    std::uint16_t type;
    std::uint16_t payloadLength;

    uint8_t *payload() {
      return (uint8_t *) (this + 1);
    }
  };

  struct control_rumble_t {
    control_header_v2 header;

    std::uint32_t useless;

    std::uint16_t id;
    std::uint16_t lowfreq;
    std::uint16_t highfreq;
  };

  struct control_rumble_triggers_t {
    control_header_v2 header;

    std::uint16_t id;
    std::uint16_t left;
    std::uint16_t right;
  };

  struct control_set_motion_event_t {
    control_header_v2 header;

    std::uint16_t id;
    std::uint16_t reportrate;
    std::uint8_t type;
  };

  struct control_set_rgb_led_t {
    control_header_v2 header;

    std::uint16_t id;
    std::uint8_t r;
    std::uint8_t g;
    std::uint8_t b;
  };

  struct control_adaptive_triggers_t {
    control_header_v2 header;

    std::uint16_t id;
    /**
     * 0x04 - Right trigger
     * 0x08 - Left trigger
     */
    std::uint8_t event_flags;
    std::uint8_t type_left;
    std::uint8_t type_right;
    std::uint8_t left[DS_EFFECT_PAYLOAD_SIZE];
    std::uint8_t right[DS_EFFECT_PAYLOAD_SIZE];
  };

  /**
   * A Steam Controller (2026) haptic output report for a client with the real pads
   * (LI_CCAP_STEAM_HAPTIC): `report` holds it as the host wrote it, id first, `length` bytes.
   */
  struct control_steam_haptic_t {
    control_header_v2 header;

    std::uint16_t id;
    std::uint8_t length;
    std::uint8_t report[STEAM_HAPTIC_REPORT_MAX];
  };

  /**
   * A Steam Controller (2026) settings write for a client that drives the real controller
   * (LI_CCAP_STEAM_SETTINGS): `command` 0x87 with `count` (id, lo, hi) triples, or 0x8E with none.
   * Fixed size; the client reads the whole triple array and trusts `count`.
   */
  struct control_steam_settings_t {
    control_header_v2 header;

    std::uint16_t id;
    std::uint8_t command;
    std::uint8_t count;
    std::uint8_t triples[STEAM_SETTINGS_PAYLOAD_SIZE];
  };

  struct control_hdr_mode_t {
    control_header_v2 header;

    std::uint8_t enabled;

    // Sunshine protocol extension
    SS_HDR_METADATA metadata;
  };

#pragma pack(pop)

  static inline void while_starting_do_nothing(std::atomic<session::state_e> &state) {
    while (state.load(std::memory_order_acquire) == session::state_e::STARTING) {
      std::this_thread::sleep_for(1ms);
    }
  }

  struct broadcast_ctx_t {
    rust_stream_t *rust = nullptr;

    std::thread recv_thread;
    std::thread video_thread;
    std::thread audio_thread;
    std::thread control_thread;

    // All active sessions (including those still waiting for a peer to connect)
    sync_util::sync_t<std::vector<session_t *>> sessions;
  };

  enum class stop_reason_e {
    none,
    abrupt,
    graceful,
  };

  struct session_t {
    std::shared_ptr<void> display_power_guard;
    std::shared_ptr<void> audio_context_guard;
    std::shared_ptr<void> normal_display_capture;
    std::optional<display_target::descriptor_t> exact_monitor_target;
    std::shared_ptr<void> exact_target_hold;
    config_t config;
    int stream_fps = 0;
    std::uint32_t client_display_refresh_millihz = 0;
    bool secondary_game_client = false;
    remote_session::role_e remote_role {remote_session::role_e::game};
    bool app_window {};  ///< app-window session: lives independently of the configured application
    std::string desk_client;  ///< desk session: the client whose desk this streams
    bool hide_cursor {};  ///< this session asked for the host cursor to be left out
    std::uint64_t remote_role_generation {};
    std::string monitor_profile_uuid;
    bool input_only {};
    bool audio_disabled {};
    std::atomic_bool client_disconnected {false};

    safe::mail_t mail;

    input::input_t input;

    std::thread audioThread;
    std::thread videoThread;

    safe::shared_t<broadcast_ctx_t>::ptr_t broadcast_ref;
    std::unique_ptr<rust_stream_session_t, rust_stream_session_deleter_t> rust;

    struct {
      crypto::aes_t key;
      crypto::aes_t iv;
      std::string ping_payload;
      std::uint32_t connect_data;
    } launch;

    boost::asio::ip::address localAddress;

    struct {
      udp::endpoint peer;

      safe::mail_raw_t::event_t<bool> idr_events;
      safe::mail_raw_t::event_t<std::pair<int64_t, int64_t>> invalidate_ref_frames_events;
      safe::mail_raw_t::event_t<int> bitrate_events;
      safe::mail_raw_t::event_t<std::pair<int, int>> desk_resize_events;
      // The HTTP bitrate control path runs concurrently with the UDP sender.
      // Keep its per-frame pacing input atomic instead of racing on monitor config.
      std::atomic<int> pacing_bitrate_kbps {0};

      std::unique_ptr<platf::deinit_t> qos;
    } video;

    struct {
      std::unique_ptr<platf::deinit_t> qos;
    } audio;

    struct {
      // Control thread only
      bool connected = false;

      platf::feedback_queue_t feedback_queue;
      std::array<haptics_gain_t, platf::MAX_GAMEPADS> haptics_gains;
      std::atomic_bool pcm_negotiation_warning_logged {false};
      std::array<std::atomic_bool, platf::MAX_GAMEPADS> pcm_send_success_logged {};
      std::array<std::atomic_bool, platf::MAX_GAMEPADS> pcm_send_failure_logged {};
      std::array<std::atomic_bool, platf::MAX_GAMEPADS> vigem_rumble_send_success_logged {};
      std::array<std::atomic_bool, platf::MAX_GAMEPADS> vigem_rumble_send_failure_logged {};
      safe::mail_raw_t::event_t<video::hdr_info_t> hdr_queue;
      std::uint64_t host_cursor_serial = 0;
      std::vector<std::uint64_t> host_cursor_images;  ///< the client's cached image ids, most recent first
    } control;

    std::uint32_t launch_session_id;
    std::mutex metadata_mutex;
    std::string device_name;
    std::string history_device_name;
    std::string device_uuid;
    // Per-stream identifier used by the session_history subsystem. Distinct
    // from device_uuid so that consecutive streams from the same Moonlight
    // client produce separate history rows.
    std::string history_uuid;
    std::string stream_gpu_model;

    safe::mail_raw_t::event_t<bool> shutdown_event;
    safe::signal_t controlEnd;

    std::atomic<session::state_e> state;
    std::atomic<stop_reason_e> stop_reason {stop_reason_e::none};

    // Real-time performance counters (updated by broadcast/control threads)
    struct {
      std::atomic<std::uint32_t> idr_requests {0};
      std::atomic<std::uint32_t> invalidate_ref_count {0};
      std::atomic<std::int64_t> client_reported_losses {0};
      std::chrono::steady_clock::time_point start_time {std::chrono::steady_clock::now()};
    } stats;

#if defined(_WIN32) || defined(__linux__)
    struct {
      bool active = false;
      std::array<std::uint8_t, 16> guid_bytes {};
    } virtual_display;
#endif
  };

  int start_broadcast(broadcast_ctx_t &ctx);
  void end_broadcast(broadcast_ctx_t &ctx);

  static auto broadcast = safe::make_shared<broadcast_ctx_t>(start_broadcast, end_broadcast);

  static broadcast_runtime::controls_t<broadcast_ctx_t> broadcast_controls {
    broadcast,
    [](broadcast_ctx_t &ctx, const broadcast_runtime::session_action_t &action) {
      auto lg = ctx.sessions.lock();
      std::vector<broadcast_runtime::session_control_t> sessions;
      sessions.reserve(ctx.sessions->size());
      for (auto *session : *ctx.sessions) {
        if (session) {
          sessions.push_back({session->device_uuid, session->config.monitor.bitrate, session->config.monitor.client_requested_bitrate,
                              session->video.pacing_bitrate_kbps, session->video.bitrate_events});
        }
      }
      return action(sessions);
    }
  };

  namespace {
    std::atomic<std::int64_t> g_video_epoch_ns {0};
  }

  std::uint32_t video_clock_now() {
    using rtp_tick = std::chrono::duration<std::uint32_t, std::ratio<1, 90000>>;
    const auto epoch = std::chrono::steady_clock::time_point(std::chrono::nanoseconds(g_video_epoch_ns.load(std::memory_order_relaxed)));
    return std::chrono::round<rtp_tick>(std::chrono::steady_clock::now() - epoch).count();
  }

  int set_bitrate_for_sessions(const std::string &client_uuid, int bitrate_kbps) {
    return broadcast_controls.set_bitrate_for_sessions(client_uuid, bitrate_kbps);
  }

  int resize_desk_sessions(const std::string &client_uuid, int width, int height) {
    if (client_uuid.empty() || width <= 0 || height <= 0) return 0;
    auto ref = broadcast.try_ref();
    if (!ref) return 0;
    auto &ctx = *ref.get();
    auto lg = ctx.sessions.lock();
    int count = 0;
    for (auto *s : *ctx.sessions) {
      if (!s || !s->video.desk_resize_events || s->config.monitor.desk_client != client_uuid) continue;
      if (s->state.load(std::memory_order_acquire) != session::state_e::RUNNING) continue;
      // PyroWave's encode loop doesn't rebuild for a new size: the client reconnects
      if (s->config.monitor.videoFormat == 3) continue;
      s->config.monitor.width = width;
      s->config.monitor.height = height;
      s->video.desk_resize_events->raise(std::make_pair(width, height));
      ++count;
    }
    return count;
  }

  static const char *state_name(session::state_e st) {
    switch (st) {
      case session::state_e::STOPPED: return "stopped";
      case session::state_e::STOPPING: return "stopping";
      case session::state_e::STARTING: return "starting";
      case session::state_e::RUNNING: return "running";
      default: return "unknown";
    }
  }

  std::vector<session_info_t> get_all_session_info() {
    std::vector<session_info_t> result;
    auto now = std::chrono::steady_clock::now();
    auto sessions = rtsp_stream::get_sessions_snapshot();
    result.reserve(sessions.size());
    for (auto &session : sessions) {
      if (!session) continue;

      session_info_t info;
      {
        std::lock_guard lg {session->metadata_mutex};
        info.uuid = session->history_uuid;
        info.device_name = !session->history_device_name.empty() ? session->history_device_name : session->device_name;
        info.stream_gpu_model = session->stream_gpu_model;
      }
      info.width = session->config.monitor.width;
      info.height = session->config.monitor.height;
      info.fps = session->stream_fps;
      info.encoder_bitrate_kbps = session->config.monitor.bitrate;
      info.requested_bitrate_kbps = session->config.monitor.client_requested_bitrate
                                      ? session->config.monitor.client_requested_bitrate
                                      : session->config.monitor.bitrate;
      info.video_format = session->config.monitor.videoFormat;
      info.dynamic_range = session->config.monitor.dynamicRange;
      info.hdr = session->config.monitor.dynamicRange != 0 &&
                 !session->config.monitor.prefer_sdr_10bit &&
                 !session->config.monitor.force_sdr;
      info.yuv444 = session->config.monitor.chromaSamplingType != 0;
      info.audio_channels = session->audio_disabled ? 0 : session->config.audio.channels;
      info.state = state_name(session->state.load(std::memory_order_relaxed));

      // Real-time performance counters
      rust_stream_video_stats_t video {};
      if (session->rust) {
        rust_stream_video_stats(session->rust.get(), &video);
      }
      info.frames_sent = video.frames_sent;
      info.packets_sent = video.packets_sent;
      info.bytes_sent = video.bytes_sent;
      info.idr_requests = session->stats.idr_requests.load(std::memory_order_relaxed);
      info.invalidate_ref_count = session->stats.invalidate_ref_count.load(std::memory_order_relaxed);
      info.client_reported_losses = session->stats.client_reported_losses.load(std::memory_order_relaxed);
      info.encode_latency_ms = video.encode_latency_us10 / 10.0;
      info.last_frame_index = video.last_frame_index;
      info.uptime_seconds = std::chrono::duration<double>(now - session->stats.start_time).count();

      result.push_back(std::move(info));
    }
    return result;
  }

#ifdef _WIN32
  struct deferred_stream_start_t {
    std::optional<framegen::stream_start_policy_t> policy;
  };

  std::mutex &deferred_stream_start_mutex() {
    static std::mutex m;
    return m;
  }

  std::optional<deferred_stream_start_t> &deferred_stream_start_state() {
    static std::optional<deferred_stream_start_t> state;
    return state;
  }

  bool user_session_ready() {
    HANDLE user_token = platf::dxgi::retrieve_users_token(false);
    if (!user_token) {
      return false;
    }
    CloseHandle(user_token);
    return true;
  }

  bool rtsp_stream_start_actions_still_needed() {
    return session::running_sessions.load(std::memory_order_acquire) != 0;
  }

  void defer_stream_start_actions(deferred_stream_start_t deferred) {
    std::lock_guard<std::mutex> lock(deferred_stream_start_mutex());
    deferred_stream_start_state() = std::move(deferred);
  }

  void clear_deferred_stream_start_actions() {
    std::lock_guard<std::mutex> lock(deferred_stream_start_mutex());
    deferred_stream_start_state().reset();
  }

  bool apply_deferred_stream_start_actions_if_ready() {
    {
      // The control-broadcast thread polls this every iteration at critical priority.
      // Check the cheap flag before any syscall or the process-wide lifecycle gate so a
      // long-running launch/teardown holding that gate cannot stall client input feedback.
      // The authoritative re-check below still runs under the gate.
      std::lock_guard<std::mutex> lock(deferred_stream_start_mutex());
      if (!deferred_stream_start_state()) {
        return false;
      }
    }

    if (!user_session_ready()) {
      return false;
    }

    return deferred_start::try_apply_with_lifecycle_gate(
      nvhttp::stream_lifecycle_mutex(),
      [&]() {
        std::optional<deferred_stream_start_t> deferred;
        {
          std::lock_guard<std::mutex> lock(deferred_stream_start_mutex());
          if (!deferred_stream_start_state()) {
            return false;
          }
          deferred = std::move(deferred_stream_start_state());
          deferred_stream_start_state().reset();
        }

        if (!rtsp_stream_start_actions_still_needed()) {
          BOOST_LOG(debug) << "Stream-start actions skipped because no active RTSP stream remains.";
          return false;
        }

        BOOST_LOG(info) << "Stream-start actions applied after user session became available.";
        if (deferred->policy) {
          platf::frame_limiter_streaming_start(
            platf::frame_limiter_owner::rtsp,
            *deferred->policy
          );
        }
        session::start_shared_platform_if_needed();
        return true;
      }
    );
  }
#endif

  /**
   * @brief Pass gamepad feedback data back to the client.
   * @param session The session object.
   * @param msg The message to pass.
   * @return 0 on success.
   */
  static int send_control(session_t *session, std::string_view plaintext, bool haptics = false) {
    return rust_stream_control_send(session->rust.get(), reinterpret_cast<const std::uint8_t *>(plaintext.data()), plaintext.size(), haptics) ? 0 : -1;
  }

  int send_feedback_msg(session_t *session, platf::gamepad_feedback_msg_t &msg) {
    if (!session->control.connected) {
      BOOST_LOG(warning) << "Couldn't send gamepad feedback data, still waiting for PING from Moonlight"sv;
      // Still waiting for PING from Moonlight
      return -1;
    }

    std::string payload;
    if (msg.type == platf::gamepad_feedback_e::speaker_pcm) {
      const auto plaintext = controller_speaker_pcm::encode(session->config.mlFeatureFlags, session->config.controlProtocolType, msg.id, msg.data.speaker, msg.speaker_epoch);
      if (!plaintext) {
        return 0;
      }
      payload.assign(reinterpret_cast<const char *>(plaintext->data()), plaintext->size());
    } else if (msg.type == platf::gamepad_feedback_e::haptics_pcm) {
      if (!(session->config.mlFeatureFlags & ML_FF_HAPTICS_PCM)) {
        // PCM arrives in frequent chunks; report missing negotiation once per session.
        if (!session->control.pcm_negotiation_warning_logged.exchange(true, std::memory_order_relaxed)) {
          BOOST_LOG(warning) << "Dropping waveform haptics because the client session did not negotiate PCM feedback support; mlFeatureFlags="
                             << session->config.mlFeatureFlags;
        }
        return 0;
      }
      std::array<std::uint8_t, sizeof(control_header_v2) + ML_HAPTICS_MAX_PAYLOAD> plaintext {};
      auto *bytes = plaintext.data();
      MlHapticsWrite16(bytes, ML_HAPTICS_PACKET_TYPE);
      MlHapticsWrite16(bytes + 2, ML_HAPTICS_MAX_PAYLOAD);
      bytes += sizeof(control_header_v2);
      bytes[0] = bytes[1] = 1;
      MlHapticsWrite16(bytes + 2, msg.id);
      MlHapticsWrite32(bytes + 4, msg.data.haptics.sequence);
      MlHapticsWrite16(bytes + 8, ML_HAPTICS_MAX_FRAMES);
      std::memcpy(bytes + ML_HAPTICS_HEADER_SIZE, msg.data.haptics.samples.data(), msg.data.haptics.samples.size());
      if (msg.id < session->control.haptics_gains.size()) {
        session->control.haptics_gains[msg.id].apply(
          std::span(bytes + ML_HAPTICS_HEADER_SIZE, msg.data.haptics.samples.size()),
          config::input.dualsense_haptics_gain,
          msg.data.haptics.sequence,
          std::chrono::steady_clock::now()
        );
      }
      payload.assign(reinterpret_cast<const char *>(plaintext.data()), plaintext.size());
    } else if (msg.type == platf::gamepad_feedback_e::rumble) {
      control_rumble_t plaintext;
      plaintext.header.type = packetTypes[IDX_RUMBLE_DATA];
      plaintext.header.payloadLength = sizeof(plaintext) - sizeof(control_header_v2);

      auto &data = msg.data.rumble;

      plaintext.useless = 0xC0FFEE;
      plaintext.id = util::endian::little(msg.id);
      plaintext.lowfreq = util::endian::little(data.lowfreq);
      plaintext.highfreq = util::endian::little(data.highfreq);

      BOOST_LOG(verbose) << "Rumble: "sv << msg.id << " :: "sv << util::hex(data.lowfreq).to_string_view() << " :: "sv << util::hex(data.highfreq).to_string_view();
      payload = util::view(plaintext);
    } else if (msg.type == platf::gamepad_feedback_e::rumble_triggers) {
      control_rumble_triggers_t plaintext;
      plaintext.header.type = packetTypes[IDX_RUMBLE_TRIGGER_DATA];
      plaintext.header.payloadLength = sizeof(plaintext) - sizeof(control_header_v2);

      auto &data = msg.data.rumble_triggers;

      plaintext.id = util::endian::little(msg.id);
      plaintext.left = util::endian::little(data.left_trigger);
      plaintext.right = util::endian::little(data.right_trigger);

      BOOST_LOG(verbose) << "Rumble triggers: "sv << msg.id << " :: "sv << util::hex(data.left_trigger).to_string_view() << " :: "sv << util::hex(data.right_trigger).to_string_view();
      payload = util::view(plaintext);
    } else if (msg.type == platf::gamepad_feedback_e::set_motion_event_state) {
      control_set_motion_event_t plaintext;
      plaintext.header.type = packetTypes[IDX_SET_MOTION_EVENT];
      plaintext.header.payloadLength = sizeof(plaintext) - sizeof(control_header_v2);

      auto &data = msg.data.motion_event_state;

      plaintext.id = util::endian::little(msg.id);
      plaintext.reportrate = util::endian::little(data.report_rate);
      plaintext.type = data.motion_type;

      BOOST_LOG(verbose) << "Motion event state: "sv << msg.id << " :: "sv << util::hex(data.report_rate).to_string_view() << " :: "sv << util::hex(data.motion_type).to_string_view();
      payload = util::view(plaintext);
    } else if (msg.type == platf::gamepad_feedback_e::set_rgb_led) {
      control_set_rgb_led_t plaintext;
      plaintext.header.type = packetTypes[IDX_SET_RGB_LED];
      plaintext.header.payloadLength = sizeof(plaintext) - sizeof(control_header_v2);

      auto &data = msg.data.rgb_led;

      plaintext.id = util::endian::little(msg.id);
      plaintext.r = data.r;
      plaintext.g = data.g;
      plaintext.b = data.b;

      BOOST_LOG(verbose) << "RGB: "sv << msg.id << " :: "sv << util::hex(data.r).to_string_view() << util::hex(data.g).to_string_view() << util::hex(data.b).to_string_view();
      payload = util::view(plaintext);
    } else if (msg.type == platf::gamepad_feedback_e::set_adaptive_triggers) {
      control_adaptive_triggers_t plaintext;
      plaintext.header.type = packetTypes[IDX_SET_ADAPTIVE_TRIGGERS];
      plaintext.header.payloadLength = sizeof(plaintext) - sizeof(control_header_v2);

      plaintext.id = util::endian::little(msg.id);
      plaintext.event_flags = msg.data.adaptive_triggers.event_flags;
      plaintext.type_left = msg.data.adaptive_triggers.type_left;
      std::ranges::copy(msg.data.adaptive_triggers.left, plaintext.left);
      plaintext.type_right = msg.data.adaptive_triggers.type_right;
      std::ranges::copy(msg.data.adaptive_triggers.right, plaintext.right);

      payload = util::view(plaintext);
    } else if (msg.type == platf::gamepad_feedback_e::steam_haptic) {
      control_steam_haptic_t plaintext {};
      plaintext.header.type = packetTypes[IDX_STEAM_HAPTIC];
      plaintext.header.payloadLength = sizeof(plaintext) - sizeof(control_header_v2);

      plaintext.id = util::endian::little(msg.id);
      plaintext.length = msg.data.steam_haptic.length;
      std::ranges::copy(msg.data.steam_haptic.report, plaintext.report);

      payload = util::view(plaintext);
    } else if (msg.type == platf::gamepad_feedback_e::steam_settings) {
      control_steam_settings_t plaintext {};
      plaintext.header.type = packetTypes[IDX_STEAM_SETTINGS];
      plaintext.header.payloadLength = sizeof(plaintext) - sizeof(control_header_v2);

      plaintext.id = util::endian::little(msg.id);
      plaintext.command = msg.data.steam_settings.command;
      plaintext.count = msg.data.steam_settings.count;
      std::ranges::copy(msg.data.steam_settings.triples, plaintext.triples);

      payload = util::view(plaintext);
    } else {
      BOOST_LOG(error) << "Unknown gamepad feedback message type"sv;
      return -1;
    }

    const auto send_result = detail::send_and_observe_result(
      [&] {
        if (msg.type == platf::gamepad_feedback_e::speaker_pcm) {
          // Encryption is complete. Serialize only ENet queue admission with
          // epoch reset, not network flushing or the producer slot mutex.
          return controller_speaker_pcm::enqueue_if_current(msg.speaker_epoch, msg.data.speaker.generation, [&] {
            return send_control(session, payload, true);
          });
        }
        return send_control(session, payload, msg.type == platf::gamepad_feedback_e::haptics_pcm);
      },
      [&](const int result) {
        if (msg.type == platf::gamepad_feedback_e::haptics_pcm &&
            msg.id < session->control.pcm_send_success_logged.size() &&
            detail::claim_first_send_result_log(result,
              session->control.pcm_send_success_logged[msg.id],
              session->control.pcm_send_failure_logged[msg.id])) {
          BOOST_LOG(debug) << "Waveform haptics ENet queue " << (result == 0 ? "accepted" : "rejected")
                           << " frame; client-relative controller index=" << msg.id
                           << "; mlFeatureFlags=" << session->config.mlFeatureFlags
                           << "; result=" << result;
        }
        if (!msg.from_vigem ||
            msg.type != platf::gamepad_feedback_e::rumble ||
            msg.id >= session->control.vigem_rumble_send_success_logged.size()) {
          return;
        }

        if (!detail::claim_first_send_result_log(
              result,
              session->control.vigem_rumble_send_success_logged[msg.id],
              session->control.vigem_rumble_send_failure_logged[msg.id]
            )) {
          return;
        }

        if (result == 0) {
          BOOST_LOG(info) << "control_server.send() returned success after ENet accepted the packet into its outgoing queue for sending; ViGEm "sv
                          << detail::format_client_relative_controller_index_field(msg.id);
        } else {
          BOOST_LOG(warning) << "control_server.send() returned failure for ViGEm rumble feedback; ENet queue acceptance was not reported; result="sv
                             << result << "; "sv << detail::format_client_relative_controller_index_field(msg.id);
        }
      }
    );
    if (send_result) {
      BOOST_LOG(warning) << "Couldn't send gamepad feedback"sv;
      return -1;
    }

    return 0;
  }

  int send_hdr_mode(session_t *session, video::hdr_info_t hdr_info) {
    if (!session->control.connected) {
      BOOST_LOG(warning) << "Couldn't send HDR mode, still waiting for PING from Moonlight"sv;
      // Still waiting for PING from Moonlight
      return -1;
    }

    control_hdr_mode_t plaintext {};
    plaintext.header.type = packetTypes[IDX_HDR_MODE];
    plaintext.header.payloadLength = sizeof(control_hdr_mode_t) - sizeof(control_header_v2);

    plaintext.enabled = hdr_info->enabled;
    plaintext.metadata = hdr_info->metadata;

    if (send_control(session, util::view(plaintext))) {
      BOOST_LOG(warning) << "Couldn't send HDR mode"sv;
      return -1;
    }

    BOOST_LOG(debug) << "Sent HDR mode: " << hdr_info->enabled;
    return 0;
  }

  int send_host_cursor(session_t *session, const platf::host_cursor_t &cursor) {
    auto &images = session->control.host_cursor_images;
    const bool cached = cursor.visible && cursor.image_id != 0;
    const auto image = std::find(images.begin(), images.end(), cursor.image_id);
    const bool send_image = cached && image == images.end();

    int shift = 0;
    while (send_image && (cursor.width >> shift) * (cursor.height >> shift) > ML_HOST_CURSOR_MAX_PIXELS) {
      ++shift;
    }
    const int width = send_image ? cursor.width >> shift : 0;
    const int height = send_image ? cursor.height >> shift : 0;
    std::vector<std::uint8_t> plaintext(sizeof(control_header_v2) + ML_HOST_CURSOR_STATE_SIZE + (send_image ? ML_HOST_CURSOR_IMAGE_HEADER_SIZE + std::size_t(width) * height * 4 : 0));
    auto *bytes = plaintext.data();
    MlHapticsWrite16(bytes, ML_HOST_CURSOR_PACKET_TYPE);
    MlHapticsWrite16(bytes + 2, plaintext.size() - sizeof(control_header_v2));
    bytes += sizeof(control_header_v2);
    bytes[0] = ML_HOST_CURSOR_VERSION;
    bytes[1] = (cursor.visible ? ML_HOST_CURSOR_FLAG_VISIBLE : 0) | (send_image ? ML_HOST_CURSOR_FLAG_IMAGE : 0);
    const int state[] = {cursor.x, cursor.y, cursor.display_width, cursor.display_height};
    for (std::size_t i = 0; i < std::size(state); ++i) {
      MlHapticsWrite16(bytes + 2 + i * 2, std::clamp(state[i], 0, 0xFFFF));
    }
    const std::uint64_t image_id = cached ? cursor.image_id : 0;
    MlHapticsWrite32(bytes + 10, static_cast<std::uint32_t>(image_id));
    MlHapticsWrite32(bytes + 14, static_cast<std::uint32_t>(image_id >> 32));
    MlHapticsWrite16(bytes + 18, cursor.visible ? cursor.system_cursor : 0);
    if (send_image) {
      bytes += ML_HOST_CURSOR_STATE_SIZE;
      MlHapticsWrite16(bytes, std::clamp(cursor.hot_x, 0, 0xFFFF));
      MlHapticsWrite16(bytes + 2, std::clamp(cursor.hot_y, 0, 0xFFFF));
      MlHapticsWrite16(bytes + 4, width);
      MlHapticsWrite16(bytes + 6, height);
      bytes[8] = shift;
      auto *pixels = bytes + ML_HOST_CURSOR_IMAGE_HEADER_SIZE;
      for (int y = 0; y < height; ++y) {
        for (int x = 0; x < width; ++x) {
          std::memcpy(pixels + (std::size_t(y) * width + x) * 4, &cursor.bgra[((std::size_t(y) << shift) * cursor.width + (std::size_t(x) << shift)) * 4], 4);
        }
      }
    }

    if (send_control(session, std::string_view(reinterpret_cast<const char *>(plaintext.data()), plaintext.size()))) {
      BOOST_LOG(warning) << "Couldn't send host cursor"sv;
      return -1;
    }

    if (cached) {
      if (image != images.end()) {
        images.erase(image);
      }
      images.insert(images.begin(), cursor.image_id);
      if (images.size() > ML_HOST_CURSOR_CACHE_SIZE) {
        images.pop_back();
      }
    }
    return 0;
  }

  struct control_loop_t {
    broadcast_ctx_t &ctx;
    // Check for both the full shutdown event and the shutdown event for this
    // broadcast to ensure we can inform connected clients of our graceful
    // termination when we shut down.
    safe::mail_raw_t::event_t<bool> shutdown_event = mail::man->event<bool>(mail::shutdown);
    safe::mail_raw_t::event_t<bool> broadcast_shutdown_event = mail::man->event<bool>(mail::broadcast_shutdown);
    std::optional<std::chrono::steady_clock::time_point> process_terminated_since;
    std::mutex host_cursor_mutex;
    std::shared_ptr<const platf::host_cursor_t> host_cursor;
    std::uint64_t host_cursor_serial = 0;
    std::unique_ptr<platf::deinit_t> host_cursor_watcher;
  };

  static int control_tick(void *context, bool peers_disconnecting) {
    auto &loop = *static_cast<control_loop_t *>(context);
    if (loop.shutdown_event->peek() || loop.broadcast_shutdown_event->peek()) {
      return -1;
    }

    constexpr auto pending_peer_termination_grace = std::chrono::seconds(1);
    // running() performs synchronous process cleanup when it observes an
    // exited app. current_app_id() then gives the logical lifetime without
    // mistaking lifecycle-gate contention for a terminal app exit.
    (void) proc::proc.running();
    const bool launch_or_startup_pending = rtsp_stream::has_pending_launch_or_startup();
    const bool game_runtime_active = proc::proc.current_app_id() > 0;
    bool has_processless_live_session = false;
    bool haptics_client = false;
    bool has_game_session_pending_or_draining = false;

    {
      auto lg = loop.ctx.sessions.lock();

      auto now = std::chrono::steady_clock::now();
      if (game_runtime_active) {
        loop.process_terminated_since.reset();
      } else if (!loop.process_terminated_since) {
        loop.process_terminated_since = now;
      }

      for (auto session : *loop.ctx.sessions) {
        // Don't perform additional session processing if we're shutting down
        if (loop.shutdown_event->peek() || loop.broadcast_shutdown_event->peek()) {
          break;
        }

        // The gamepad feedback queues below are drained only by this loop, so a
        // session with a controller attached needs the short wait too: a Steam
        // haptic click or a rumble stop must not sit for up to 150 ms.
        haptics_client |= (session->config.mlFeatureFlags & ML_FF_HAPTICS_PCM) != 0 ||
                          rust_input_has_gamepad(session->input.get());

        // App-window sessions are not tied to the configured application.
        const bool game_session_requires_shutdown =
          !session->app_window &&
          rtsp_stream::pending_policy::game_session_requires_shutdown(
            game_runtime_active,
            session->remote_role
          );

        // Remember if we have a session that's waiting for a peer to connect to the
        // control stream. This ensures the clients are properly notified even when
        // the app terminates before they finish connecting.
        if (!session->control.connected) {
          if (game_session_requires_shutdown && loop.process_terminated_since &&
              now - *loop.process_terminated_since >= pending_peer_termination_grace) {
            BOOST_LOG(info) << "Stopping pending control session because the app terminated before the peer connected."sv;
            session::stop(*session);
            has_game_session_pending_or_draining = true;
            continue;
          }
          if (session->remote_role == remote_session::role_e::game && !session->app_window) {
            has_game_session_pending_or_draining = true;
          } else {
            has_processless_live_session = true;
          }
          continue;
        }

        if (game_session_requires_shutdown) {
          BOOST_LOG(info) << "Stopping game control session because the app terminated."sv;
          session::graceful_stop(*session);
          has_game_session_pending_or_draining = true;
          continue;
        }

        if (session->remote_role != remote_session::role_e::game || session->app_window) {
          has_processless_live_session = true;
        }
        auto &feedback_queue = session->control.feedback_queue;
        // A retiring controller discards its queued output from another
        // thread without waking consumers, so a peek() followed by a
        // blocking pop() could wait forever on an item that is gone.
        // Dequeue atomically instead; the loop ends when the mailbox is
        // empty or stopped.
        while (auto feedback_msg = feedback_queue->try_pop()) {
          send_feedback_msg(session, *feedback_msg);
        }

        auto &hdr_queue = session->control.hdr_queue;
        while (hdr_queue->peek()) {
          auto hdr_info = hdr_queue->pop();

          send_hdr_mode(session, std::move(hdr_info));
        }

        // Desk sessions get the host cursor from the desk layout instead
        if (session->hide_cursor && !session->app_window) {
          if (!loop.host_cursor_watcher) {
            loop.host_cursor_watcher = platf::watch_host_cursor([&loop](platf::host_cursor_t cursor) {
              auto shared = std::make_shared<const platf::host_cursor_t>(std::move(cursor));
              std::lock_guard lock {loop.host_cursor_mutex};
              loop.host_cursor = std::move(shared);
              ++loop.host_cursor_serial;
            });
          }
          std::unique_lock lock {loop.host_cursor_mutex};
          if (session->control.host_cursor_serial != loop.host_cursor_serial) {
            const auto cursor = loop.host_cursor;
            const auto serial = loop.host_cursor_serial;
            lock.unlock();
            if (send_host_cursor(session, *cursor) == 0) {
              session->control.host_cursor_serial = serial;
            }
          }
        }
      }
    }

#ifdef _WIN32
    if (session::running_sessions.load(std::memory_order_relaxed) > 0) {
      (void) display_helper_integration::apply_pending_if_ready();
      (void) apply_deferred_stream_start_actions_if_ready();
    }
#endif

    // Remote Input and Remote Monitor deliberately have no configured app
    // process. Keep the shared control server alive across both the gap
    // before RTSP publishes the session and the complete live transport.
    if (!rtsp_stream::pending_policy::control_server_should_remain_alive(
          game_runtime_active || launch_or_startup_pending,
          has_processless_live_session,
          has_game_session_pending_or_draining || peers_disconnecting
        )) {
      BOOST_LOG(info) << "Process terminated"sv;
      return -1;
    }

    // Haptic samples and gamepad feedback must keep flowing even when the player
    // is not moving.
    // ENet can't be woken from another thread: cursor changes wait for input or this timeout.
    return haptics_client || loop.host_cursor_watcher ? 5 : 150;
  }

  static void control_event(void *context, void *session_p, const rust_stream_event_t *event) {
    auto &loop = *static_cast<control_loop_t *>(context);
    auto session = static_cast<session_t *>(session_p);
    const std::string_view data {event->data.data, event->data.length};
    const auto leave = [&] {
      {
        auto lg = loop.ctx.sessions.lock();
        std::erase(*loop.ctx.sessions, session);
      }
      session->controlEnd.raise(true);
    };

    switch (event->type) {
      case rust_stream_event_e::connected:
        {
          // Use the local address from the control connection as the source address
          // for other communications to the client. This is necessary to ensure
          // proper routing on multi-homed hosts.
          boost::system::error_code ec;
          session->localAddress = boost::asio::ip::make_address(std::string {data}, ec);
          if (ec) {
            BOOST_LOG(error) << "Invalid control local address ["sv << data << "]: "sv << ec.message();
          }
          session->control.connected = true;
          rtsp_stream::launch_session_clear(session->launch_session_id);
        }
        break;
      case rust_stream_event_e::disconnected:
        session->client_disconnected.store(true, std::memory_order_release);
        session::stop(*session);
        break;
      case rust_stream_event_e::stop:
        session::stop(*session);
        break;
      case rust_stream_event_e::request_idr:
        saturating_add_relaxed(session->stats.idr_requests, 1u);
        // Every PyroWave frame is intra-coded; the next frame already recovers.
        if (session->config.monitor.videoFormat != pyrowave::protocol::BITSTREAM_FORMAT) {
          session->video.idr_events->raise(true);
        }
        break;
      case rust_stream_event_e::invalidate_ref_frames:
        saturating_add_relaxed(session->stats.invalidate_ref_count, 1u);
        // PyroWave frames reference nothing (see the IDR handler).
        if (session->config.monitor.videoFormat != pyrowave::protocol::BITSTREAM_FORMAT) {
          session->video.invalidate_ref_frames_events->raise(std::make_pair(event->first, event->last));
        }
        break;
      case rust_stream_event_e::loss:
        saturating_add_relaxed(session->stats.client_reported_losses, event->first);
        break;
      case rust_stream_event_e::input:
        rust_input_queue(session->input.get(), reinterpret_cast<const std::uint8_t *>(data.data()), data.size());
        break;
      case rust_stream_event_e::ended:
        leave();
        break;
      case rust_stream_event_e::shutdown:
        rust_input_reset(session->input.get());
        session->shutdown_event->raise(true);
        leave();
        break;
    }
  }

  void controlBroadcastThread(broadcast_ctx_t *ctx) {
    // This thread handles latency-sensitive control messages
    platf::set_thread_name("stream::controlBroadcast");
    platf::adjust_thread_priority(platf::thread_priority_e::critical);

    control_loop_t loop {*ctx};
    rust_stream_run_control(ctx->rust, {&loop, control_tick, control_event});
  }

  void recvThread(broadcast_ctx_t &ctx) {
    platf::set_thread_name("stream::recv");
    rust_stream_receive(ctx.rust);
  }

  static std::uint64_t video_route([[maybe_unused]] void *context, [[maybe_unused]] std::uint64_t *interface_id, [[maybe_unused]] void *alias, [[maybe_unused]] rust_write_bytes_t write_alias) {
#if defined(_WIN32) || defined(__linux__)
    const auto session = static_cast<session_t *>(context);
    platf::routed_link_info_t link;
    const auto bps = platf::routed_link_bps(session->localAddress, session->video.peer.address(), &link);
  #ifdef _WIN32
    *interface_id = link.luid;
    const auto description = link.alias + " (ifType " + std::to_string(link.if_type) + ", transmit " + std::to_string(link.transmit_bps / 1'000'000) + " Mbps)";
  #else
    *interface_id = link.if_index;
    const auto description = link.alias + " (transmit " + std::to_string(link.transmit_bps / 1'000'000) + " Mbps)";
  #endif
    if (!link.alias.empty()) {
      write_alias(alias, reinterpret_cast<const std::uint8_t *>(description.data()), description.size());
    }
    return bps;
#else
    return 0;
#endif
  }

  void videoBroadcastThread() {
    auto shutdown_event = mail::man->event<bool>(mail::broadcast_shutdown);
    auto packets = mail::man->queue<video::packet_t>(mail::video_packets);
    const auto video_epoch = std::chrono::steady_clock::now();
    g_video_epoch_ns.store(std::chrono::duration_cast<std::chrono::nanoseconds>(video_epoch.time_since_epoch()).count(), std::memory_order_relaxed);

    // Video traffic is sent on this thread
    platf::set_thread_name("stream::videoBroadcast");
    platf::adjust_thread_priority(platf::thread_priority_e::high);

    const auto ns = [](std::optional<std::chrono::steady_clock::time_point> time) -> std::int64_t {
      return time ? std::chrono::duration_cast<std::chrono::nanoseconds>(time->time_since_epoch()).count() : 0;
    };
    std::vector<rust_video_replacement_t> replacements;
    while (auto packet = packets->pop()) {
      if (shutdown_event->peek()) {
        break;
      }

      auto session = (session_t *) packet->channel_data;
      if (!session) {
        continue;
      }
      const auto now = std::chrono::steady_clock::now();

      replacements.clear();
      if (packet->is_idr() && packet->replacements) {
        for (const auto &replacement : *packet->replacements) {
          replacements.push_back({{replacement.old.data(), replacement.old.size()}, {replacement._new.data(), replacement._new.size()}});
        }
      }
      auto captured = packet->frame_timestamp;
#ifdef _WIN32
      if (captured) {
        // WGC composition times sit on the virtual display's refresh grid.
        // Place the frame by the game's present cadence now that ETW has
        // had the encode time to deliver those presents.
        captured = platf::dxgi::present_timing::refine_send_timestamp(*captured);
      }
#endif
      const rust_video_frame_t frame {
        .data = packet->data(),
        .length = packet->data_size(),
        .replacements = replacements.data(),
        .replacement_count = replacements.size(),
        .index = packet->frame_index(),
        .idr = packet->is_idr(),
        .after_ref_frame_invalidation = packet->after_ref_frame_invalidation,
        .bitrate_kbps = session->video.pacing_bitrate_kbps.load(std::memory_order_relaxed),
        .pyrowave_critical_bytes = packet->pyrowave_critical_bytes,
        .pyrowave_detail_fec_percentage = packet->pyrowave_detail_fec_percentage,
        .pyrowave_frame_wire_budget = packet->pyrowave_frame_wire_budget,
        .now = ns(now),
        .epoch = ns(video_epoch),
        .enqueued = ns(packet->packet_enqueue_timestamp),
        .captured = ns(captured),
        .processed = ns(packet->host_processing_timestamp),
      };
      rust_stream_send_video(session->rust.get(), &frame);
    }

    shutdown_event->raise(true);
  }

  void audioBroadcastThread() {
    auto shutdown_event = mail::man->event<bool>(mail::broadcast_shutdown);
    auto packets = mail::man->queue<audio::packet_t>(mail::audio_packets);

    // Audio traffic is sent on this thread
    platf::set_thread_name("stream::audioBroadcast");
    platf::adjust_thread_priority(platf::thread_priority_e::high);

    while (auto packet = packets->pop()) {
      if (shutdown_event->peek()) {
        break;
      }

      TUPLE_2D_REF(channel_data, packet_data, *packet);
      auto session = (session_t *) channel_data;
      if (!session) {
        continue;
      }

      if (!rust_stream_send_audio(session->rust.get(), reinterpret_cast<const std::uint8_t *>(std::begin(packet_data)), packet_data.size())) {
        BOOST_LOG(error) << "Couldn't encode audio packet"sv;
        break;
      }
    }

    shutdown_event->raise(true);
  }

  auto broadcast_packet_queues() {
    return broadcast_runtime::packet_queues<video::packet_t, audio::packet_t>(
      mail::man,
      mail::broadcast_shutdown,
      mail::video_packets,
      mail::audio_packets
    );
  }

  int start_broadcast(broadcast_ctx_t &ctx) {
    // Keep the reset queues and shutdown post alive through worker startup.
    auto packet_queues = broadcast_packet_queues().reset_for_start();

    const auto bind_address = net::get_bind_address(net::af_from_enum_string(config::sunshine.address_family));
    ctx.rust = rust_stream_bind(bind_address.c_str(), net::map_port(CONTROL_PORT), net::map_port(VIDEO_STREAM_PORT), net::map_port(AUDIO_STREAM_PORT));
    if (!ctx.rust) {
      return -1;
    }

    ctx.video_thread = std::thread {videoBroadcastThread};
    ctx.audio_thread = std::thread {audioBroadcastThread};
    ctx.control_thread = std::thread {controlBroadcastThread, &ctx};

    ctx.recv_thread = std::thread {recvThread, std::ref(ctx)};

    return 0;
  }

  void end_broadcast(broadcast_ctx_t &ctx) {
    struct transport_t final: broadcast_runtime::transport_t {
      broadcast_ctx_t &ctx;

      explicit transport_t(broadcast_ctx_t &ctx):
          ctx {ctx} {
      }

      void stop_receiving() override {
        rust_stream_stop_receiving(ctx.rust);
      }

      void join(broadcast_runtime::worker_e worker) override {
        switch (worker) {
          case broadcast_runtime::worker_e::receive:
            BOOST_LOG(debug) << "Waiting for main listening thread to end..."sv;
            ctx.recv_thread.join();
            break;
          case broadcast_runtime::worker_e::video:
            BOOST_LOG(debug) << "Waiting for main video thread to end..."sv;
            ctx.video_thread.join();
            break;
          case broadcast_runtime::worker_e::audio:
            BOOST_LOG(debug) << "Waiting for main audio thread to end..."sv;
            ctx.audio_thread.join();
            break;
          case broadcast_runtime::worker_e::control:
            BOOST_LOG(debug) << "Waiting for main control thread to end..."sv;
            ctx.control_thread.join();
            break;
        }
      }
    } transport {ctx};

    broadcast_packet_queues().stop_and_join(transport);
    rust_stream_free(ctx.rust);
    ctx.rust = nullptr;
    BOOST_LOG(debug) << "All broadcasting threads ended"sv;
  }

  static std::optional<udp::endpoint> wait_ping(session_t *session, bool video) {
    std::string address;
    std::uint16_t port;
    const auto timeout = std::chrono::duration_cast<std::chrono::milliseconds>(config::stream.ping_timeout);
    if (!rust_stream_wait_ping(session->rust.get(), video, timeout.count(), &address, rust_write_string, &port)) {
      return std::nullopt;
    }
    return udp::endpoint {boost::asio::ip::make_address(address), port};
  }

  void videoThread(session_t *session) {
    platf::set_thread_name("session::video");
    auto fg = util::fail_guard([&]() {
      session::stop(*session);
    });

    while_starting_do_nothing(session->state);

    const auto peer = wait_ping(session, true);
    if (!peer) {
      return;
    }
    session->video.peer = *peer;

    // Enable local prioritization and QoS tagging on video traffic if requested by the client
    auto address = peer->address();
    session->video.qos = platf::enable_socket_qos(rust_stream_socket(session->broadcast_ref->rust, true), address, peer->port(), platf::qos_data_type_e::video, session->config.videoQosType != 0);

    BOOST_LOG(debug) << "Start capturing Video"sv;
    video::capture(session->mail, session->config.monitor, session);
  }

  void audioThread(session_t *session) {
    platf::set_thread_name("session::audio");
    auto fg = util::fail_guard([&]() {
      session::stop(*session);
    });

    while_starting_do_nothing(session->state);

    const auto peer = wait_ping(session, false);
    if (!peer) {
      return;
    }

    // Enable local prioritization and QoS tagging on audio traffic if requested by the client
    auto address = peer->address();
    session->audio.qos = platf::enable_socket_qos(rust_stream_socket(session->broadcast_ref->rust, false), address, peer->port(), platf::qos_data_type_e::audio, session->config.audioQosType != 0);

    BOOST_LOG(debug) << "Start capturing Audio"sv;
    audio::capture(session->mail, session->config.audio, session);
  }

  namespace session {
    std::atomic_uint running_sessions;
    std::atomic_uint frame_limiter_sessions;
    std::atomic_uint teardown_sessions;
    std::atomic_uint cleanup_reservations;
    bool shared_platform_started;
    bool shared_runtime_cleanup_armed;
    bool shared_runtime_force_display_revert_when_idle;
    bool shared_runtime_paused_restore_dispatched;
    std::optional<std::array<std::uint8_t, 16>> shared_runtime_virtual_display_guid_bytes;

    cleanup_reservation_t::cleanup_reservation_t() {
      cleanup_reservations.fetch_add(1, std::memory_order_acq_rel);
    }

    cleanup_reservation_t::~cleanup_reservation_t() {
      cleanup_reservations.fetch_sub(1, std::memory_order_acq_rel);
    }

    bool has_capture_runtime_owner(const shared_runtime_finalize_context_t &context) {
      const auto rtsp_teardown_count = teardown_sessions.load(std::memory_order_acquire);
      const bool other_rtsp_teardown =
        rtsp_teardown_count > (context.ignore_current_rtsp_teardown ? 1U : 0U);

      return rtsp_stream::has_pending_launch_or_startup() ||
             rtsp_stream::session_count_no_cleanup() > 0 ||
             running_sessions.load(std::memory_order_acquire) != 0 ||
             other_rtsp_teardown;
    }

    bool has_shared_runtime_owner(const shared_runtime_finalize_context_t &context) {
      return display_target::leases().protected_output() || has_capture_runtime_owner(context) ||
#ifdef __linux__
             remote_display_topology::instance().has_live_managed_client_identity();
#else
             remote_display_topology::instance().managed_client_identity_count() != 0;
#endif
    }

    void arm_shared_runtime_cleanup(
      const std::optional<std::array<std::uint8_t, 16>> virtual_display_guid_bytes
    ) {
      shared_runtime_cleanup_armed = true;
      if (virtual_display_guid_bytes &&
          std::any_of(
            virtual_display_guid_bytes->begin(),
            virtual_display_guid_bytes->end(),
            [](const std::uint8_t byte) {
              return byte != 0;
            }
          )) {
        shared_runtime_virtual_display_guid_bytes =
          virtual_display_guid_bytes;
      }
    }

    void release_terminated_game_displays() {
      cleanup_reservation_t cleanup_reservation;
      auto &topology = remote_display_topology::instance();
      // Resume may reserve a normal identity that proc_t never received. End
      // every game role, including paused owners, while retaining monitor roles.
      topology.release_all_normal_game_identities();
#ifdef _WIN32
      // Keep it for final idle cleanup until every capture owner has drained.
      if (has_capture_runtime_owner()) {
        return;
      }

      // Shared-mode displays have no normal identity token. Their exact GUID
      // belongs to the stream runtime, not proc_t's unused display fields.
      // Remove only that target; generic cleanup would also remove peers.
      if (shared_runtime_virtual_display_guid_bytes) {
        GUID guid {};
        std::memcpy(&guid, shared_runtime_virtual_display_guid_bytes->data(), sizeof(guid));
        const auto monitors = topology.protected_remote_monitor_client_ids();
        const bool monitor_owned = std::any_of(monitors.begin(), monitors.end(), [&](const auto &uuid) {
          const auto monitor_uuid = VDISPLAY::virtualDisplayUuidFromStableId(uuid);
          return std::memcmp(&guid, monitor_uuid.b8, sizeof(guid)) == 0;
        });
        if (!monitor_owned) {
          if (VDISPLAY::removeVirtualDisplay(guid)) {
            shared_runtime_virtual_display_guid_bytes.reset();
          } else {
            BOOST_LOG(warning) << "Failed to remove the terminated game's virtual display.";
          }
        }
      }
#endif
    }

    void start_shared_platform_if_needed() {
#ifdef _WIN32
      display_helper_integration::cancel_final_restore_display_removal();
#endif
      arm_shared_runtime_cleanup();
      shared_runtime_paused_restore_dispatched = false;
      if (shared_platform_started) {
        return;
      }

      platf::streaming_will_start();
      shared_platform_started = true;
    }

    bool finalize_shared_runtime_if_idle(
      const std::string_view reason,
      const shared_runtime_finalize_context_t &context
    ) {
      auto &topology = remote_display_topology::instance();
#ifdef __linux__
      topology.release_idle_normal_game_identities(
        proc::proc.current_app_id() > 0,
        has_capture_runtime_owner(context)
      );
#else
      topology.release_drained_normal_game_identities();
#endif
      nvhttp::reconcile_remote_monitor_owners();
      if (!shared_runtime_cleanup_armed) {
        return false;
      }

      arm_shared_runtime_cleanup(context.virtual_display_guid_bytes);
      shared_runtime_force_display_revert_when_idle =
        shared_runtime_force_display_revert_when_idle ||
        context.force_display_revert_when_idle;

      const bool capture_runtime_owned = has_capture_runtime_owner(context);
#ifdef _WIN32
      // A paused app intentionally keeps its normal identity for Resume, but
      // crash recovery has authority only while capture is live. Retire each
      // drained normal-only worker at the final capture boundary. A Remote
      // Monitor sharing that stable identity retains its worker, and any live
      // or starting peer defers this boundary for every display.
      const auto retiring_recovery_clients =
        topology.idle_normal_game_recovery_client_ids(capture_runtime_owned);
      for (const auto &client_uuid : retiring_recovery_clients) {
        const auto recovery_uuid = VDISPLAY::virtualDisplayUuidFromStableId(client_uuid);
        GUID recovery_guid {};
        static_assert(sizeof(recovery_guid) == sizeof(recovery_uuid.b8));
        std::memcpy(&recovery_guid, recovery_uuid.b8, sizeof(recovery_guid));
        VDISPLAY::cancel_virtual_display_recovery_monitor(recovery_guid);
      }
      if (!retiring_recovery_clients.empty()) {
        BOOST_LOG(info) << "Virtual display recovery: disengaged "
                        << retiring_recovery_clients.size()
                        << " paused normal-game monitor(s) at the final capture boundary.";
      }
#endif

      if (display_target::leases().protected_output() || capture_runtime_owned || topology.managed_client_identity_count() != 0) {
#ifdef _WIN32
        // A normal game's reservation survives pause for Resume. Restoring the
        // physical desktop must not release that reservation or finalize its
        // platform lifetime. Remote Monitors (even on the same identity) and
        // every live/startup/teardown capture owner remain protected.
        if (!capture_runtime_owned && !shared_runtime_paused_restore_dispatched &&
            proc::proc.current_app_id() > 0 && config::video.dd.config_revert_on_disconnect &&
            topology.physical_display_restore_allowed()) {
          shared_runtime_paused_restore_dispatched = display_helper_integration::revert(
            true, false, false, nullptr,
            display_helper_integration::RevertOwnershipPolicy::RetainPausedNormalGame
          );
        }
#endif
        return false;
      }

      config::set_runtime_output_name_override(std::nullopt);
#ifdef _WIN32
      display_helper_integration::clear_pending_apply();
      clear_deferred_stream_start_actions();
#endif

      const bool is_paused = proc::proc.current_app_id() > 0;
#ifdef _WIN32
      const bool deferred_app_revert =
        !is_paused && proc::consume_deferred_display_revert();
#else
      constexpr bool deferred_app_revert = false;
#endif
      // A restore is an asynchronous helper operation. It must keep the
      // virtual display alive while the helper restores the physical topology;
      // the teardown-only cleanup path removes it before any optional database
      // fallback and is not used for this final restore request.
      const bool display_restore_requested =
        config::video.dd.config_revert_on_disconnect ||
        deferred_app_revert ||
        (!is_paused && shared_runtime_force_display_revert_when_idle);
      const int paused_timeout_secs = std::max(0, config::video.dd.paused_virtual_display_timeout_secs);
      const bool delay_virtual_display_cleanup_due_to_pause =
        is_paused && !display_restore_requested && paused_timeout_secs > 0;
      const bool keep_virtual_display_due_to_pause =
        is_paused && !display_restore_requested && paused_timeout_secs == 0;

#ifdef _WIN32
      // This path only runs once no shared runtime owner remains, so the
      // stream has ended or entered pause/suspend. Crash recovery must not
      // recreate a virtual display for that idle session, even when the
      // display itself is kept for restore or later resume. Cancellation
      // does not remove the VDD or latch shutdown; a later launch or resume
      // arms a fresh worker.
      static_assert(platf::virtual_display_cleanup::idle_stream_disengages_recovery_monitor(true));
      VDISPLAY::cancel_all_virtual_display_recovery_monitors();
      BOOST_LOG(info) << "Virtual display recovery: disengaged after final "
                      << (is_paused ? "paused" : "ended")
                      << " stream (reason=" << reason << ").";

      if (delay_virtual_display_cleanup_due_to_pause) {
        BOOST_LOG(info) << "Display cleanup: shared stream runtime paused with revert-on-disconnect disabled; "
                        << "scheduling virtual display removal without display restore in " << paused_timeout_secs << "s.";
        schedule_paused_display_cleanup(
          std::chrono::seconds(paused_timeout_secs),
          "shared_runtime_paused",
          false,
          shared_runtime_virtual_display_guid_bytes
        );
      } else if (keep_virtual_display_due_to_pause) {
        BOOST_LOG(debug) << "Display cleanup: shared stream runtime is paused; keeping virtual display alive "
                            "(config_revert_on_disconnect=false, paused timeout disabled).";
      } else if (display_restore_requested) {
        BOOST_LOG(info) << "Display restore: final stream ended; dispatching restore while keeping virtual display alive.";
        const auto retention_policy = !is_paused && config::video.dd.remove_virtual_display_after_restore ?
          display_helper_integration::FinalRestoreDisplayPolicy::RemoveAfterRestore :
          display_helper_integration::FinalRestoreDisplayPolicy::Retain;
        if (!display_helper_integration::revert(
              true, false, false, nullptr,
              display_helper_integration::RevertOwnershipPolicy::AllOwnersMustRelease,
              retention_policy)) {
          BOOST_LOG(debug) << "Display helper: restore dispatch failed after final stream; virtual display remains active.";
        }
      } else {
        g_paused_display_cleanup_generation.fetch_add(1, std::memory_order_acq_rel);
        const auto cleanup_reason =
          is_paused ? "shared_runtime_paused" : reason;
        (void) platf::virtual_display_cleanup::run(
          cleanup_reason,
          false,
          platf::virtual_display_cleanup::revert_order_t::remove_before_restore,
          true,
          shared_runtime_virtual_display_guid_bytes,
          platf::virtual_display_cleanup::idle_stream_cleanup_recovery_policy()
        );
        if (is_paused) {
          BOOST_LOG(info) << "Display cleanup: shared stream runtime paused with revert-on-disconnect disabled; "
                          << "removed virtual display(s) without restoring physical display configuration.";
        }
      }

      VDISPLAY::restorePhysicalHdrProfiles();
      platf::rtss_set_sync_limiter_override(std::nullopt);
#elif defined(__linux__)
      if (delay_virtual_display_cleanup_due_to_pause) {
        BOOST_LOG(info) << "Linux private display: stream paused; scheduling output restore in "
                        << paused_timeout_secs << "s.";
        platf::linux_display::backend().schedule_revert(
          std::chrono::seconds(paused_timeout_secs),
          "paused-session timeout"
        );
      } else if (keep_virtual_display_due_to_pause) {
        BOOST_LOG(debug) << "Linux private display: keeping the private output active for resume.";
      } else {
        if (config::video.dd.config_revert_delay.count() > 0) {
          platf::linux_display::backend().schedule_revert(
            config::video.dd.config_revert_delay,
            "stream-end delay"
          );
        } else {
          (void) platf::linux_display::backend().revert();
        }
      }
#else
      if (display_restore_requested) {
        (void) display_helper_integration::revert();
      }
#endif

      if (shared_platform_started) {
        platf::streaming_will_stop();
        shared_platform_started = false;
      }

      // A Remote Input/Monitor record can own the runtime configuration without
      // ever launching a process. Restore the global settings once the last
      // shared owner has gone away, while preserving overrides for a paused app.
      if (proc::proc.current_app_id() <= 0) {
        config::clear_runtime_config_overrides();
        config::apply_config_now();
      }

      if (context.apply_deferred_config) {
        config::maybe_apply_deferred();
      }
      shared_runtime_cleanup_armed = false;
      shared_runtime_paused_restore_dispatched = false;
      shared_runtime_force_display_revert_when_idle = false;
      shared_runtime_virtual_display_guid_bytes.reset();
      return true;
    }

    state_e state(session_t &session) {
      return session.state.load(std::memory_order_relaxed);
    }

    bool has_running_video(const session_t &session) {
      return hardware_metrics::running_video(session.state.load(std::memory_order_relaxed) == state_e::RUNNING, session.input_only);
    }

    std::string uuid(const session_t &session) {
      return session.device_uuid;
    }

    bool uuid_match(const session_t &session, const std::string_view &uuid) {
      return session.device_uuid == uuid || session.history_uuid == uuid;
    }

    bool remote_role_match(const session_t &session, const remote_session::role_e role, const std::optional<std::uint64_t> generation) {
      return session.remote_role == role && (!generation || session.remote_role_generation == *generation);
    }

    void mark_client_disconnected(session_t &session) {
      session.client_disconnected.store(true, std::memory_order_release);
    }

    static void request_stop(session_t &session, const stop_reason_e reason) {
      while_starting_do_nothing(session.state);
      if (session.state.load(std::memory_order_acquire) != state_e::RUNNING) {
        return;
      }
      auto expected = stop_reason_e::none;
      if (!session.stop_reason.compare_exchange_strong(expected, reason)) {
        return;
      }

      // Publish shutdown effects before STOPPING lets the control owner detach
      // this session. The first cancellation keeps its original reason.
      rust_input_reset(session.input.get());
      session.shutdown_event->raise(true);
      session.state.store(state_e::STOPPING, std::memory_order_release);
      rust_stream_session_stop(session.rust.get(), reason == stop_reason_e::graceful);
    }

    void stop(session_t &session) {
      request_stop(session, stop_reason_e::abrupt);
    }

    void graceful_stop(session_t &session) {
      request_stop(session, stop_reason_e::graceful);
    }

    void join(session_t &session, const bool lifecycle_lock_held) {
      bool teardown_reserved = true;
      teardown_sessions.fetch_add(1, std::memory_order_acq_rel);
      auto teardown_reservation = util::fail_guard([&]() {
        if (teardown_reserved) {
          teardown_sessions.fetch_sub(1, std::memory_order_acq_rel);
          teardown_reserved = false;
        }
      });

      // Release input before any potentially hung capture joins.
      rust_input_reset(session.input.get());
      keyboard_language::clear();
      if (session.hide_cursor) {
        session.hide_cursor = false;
        video::add_cursor_hide_request(-1);
      }
      if (!session.desk_client.empty()) {
        app_desk::session_ended(session.desk_client);
        session.desk_client.clear();
      }

      // Current Nvidia drivers have a bug where NVENC can deadlock the encoder thread with hardware-accelerated
      // GPU scheduling enabled. If this happens, we will terminate ourselves and the service can restart.
      // The alternative is that Sunshine can never start another session until it's manually restarted.
      // Name the join stage for the watchdog so a crash bundle says outright what hung
      // (e.g. vibeshine#187 took dump archaeology to learn it was the video thread).
      auto hung_stage = std::make_shared<std::atomic<const char *>>("video thread");
      audio::join_rtsp_capture(
        session.audio_context_guard, session.videoThread, session.audioThread,
        [&] { session.controlEnd.view(); },
        [hung_stage]() -> std::shared_ptr<void> { return std::make_shared<join_deadline_t>(hung_stage); },
        [hung_stage](audio::join_stage_e stage) {
          const char *name = stage == audio::join_stage_e::video ? "video thread" :
                             stage == audio::join_stage_e::audio ? "audio thread" : "control end";
          hung_stage->store(name);
          BOOST_LOG(debug) << "Waiting for " << name << " to end...";
        }
      );
      // Watchdog coverage ends with the thread joins, which are the unbounded and
      // unrecoverable part. Everything below waits on the process-wide lifecycle
      // gate, which other threads legitimately hold for much longer than
      // kJoinDeadline: proc_t::terminate() blocks per undo command, nvhttp
      // launch/resume runs execute() plus two encoder probes under it. Trapping on
      // that is a false positive that would kill every other live stream.

      // Serialize the ownership transition and shared cleanup. Normal session
      // reaping acquires the lifecycle gate only after the blocking joins
      // above. A synchronous NVHTTP disconnect already owns that gate, so it
      // explicitly transfers the ownership contract instead of reacquiring
      // this non-recursive mutex.
      std::unique_lock<std::mutex> lifecycle_lock(nvhttp::stream_lifecycle_mutex(), std::defer_lock);
      if (!lifecycle_lock_held) {
        lifecycle_lock.lock();
      }

      // The app may already have exited, but its output must survive until
      // this capture has joined and released every encoder/conversion import.
      session.normal_display_capture.reset();
      session.config.monitor.capture_target_valid = {};
      session.exact_target_hold.reset();
      remote_display_topology::instance().release_drained_normal_game_identities();
      nvhttp::reconcile_remote_monitor_owners();

      if (session.remote_role == remote_session::role_e::monitor && !session.device_uuid.empty()) {
        const bool client_disconnected = session.client_disconnected.load(std::memory_order_acquire);
        if (remote_session::disconnect_monitor_after_stream(
              config::video.remote_monitor_disconnect_on_stream_end,
              config::video.remote_monitor_disconnect_on_client_disconnect,
              client_disconnected)) {
          const auto reason = client_disconnected ? "Remote Monitor client disconnected" : "Remote Monitor stream ended";
          if (remote_session::release_monitor(session.device_uuid, session.remote_role_generation, reason)) {
            nvhttp::notify_remote_monitor_released(session.device_uuid, session.remote_role_generation);
          }
        } else {
          // Retain the exact display and desired mode so this paired client can
          // resume the Remote Monitor without changing any peer's topology.
          remote_session::notify_monitor_transport_lost(session.device_uuid, session.remote_role_generation);
        }
      } else if (session.remote_role == remote_session::role_e::input && !session.device_uuid.empty()) {
        nvhttp::notify_remote_input_transport_lost(session.device_uuid, session.remote_role_generation);
      }

      auto lifecycle_teardown_reservation = util::fail_guard([&]() {
        if (teardown_reserved) {
          teardown_sessions.fetch_sub(1, std::memory_order_acq_rel);
          teardown_reserved = false;
        }
      });
      teardown_reservation.disable();

      [[maybe_unused]] const bool last_frame_limiter_session =
        !session.secondary_game_client && --frame_limiter_sessions == 0;
      const bool last_rtsp_session = --running_sessions == 0;
      host_stats::rtsp_session_ended();
      bool finalized_shared_runtime = false;
#ifdef _WIN32
      if (last_frame_limiter_session && !last_rtsp_session) {
        // A deferred start must not apply a departed settings owner's policy
        // while only secondary transports remain.
        {
          std::lock_guard lock(deferred_stream_start_mutex());
          if (deferred_stream_start_state()) {
            deferred_stream_start_state()->policy.reset();
          }
        }
      }
#endif
      if (last_rtsp_session) {
#if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
        if (proc::proc.current_app_id() > 0) {
          system_tray::update_tray_pausing(proc::proc.get_last_run_app_name());
        }
#endif

#ifdef _WIN32
        clear_deferred_stream_start_actions();
        const session::shared_runtime_finalize_context_t finalize_context {
          .ignore_current_rtsp_teardown = true,
          .apply_deferred_config = false,
          .virtual_display_guid_bytes = session.virtual_display.guid_bytes,
        };
        const bool shared_runtime_still_owned =
          session::has_shared_runtime_owner(finalize_context);
        platf::frame_limiter_streaming_stop(
          platf::frame_limiter_owner::rtsp,
          proc::proc.current_app_id() > 0 || shared_runtime_still_owned
        );
#else
#ifdef __linux__
        platf::frame_limiter_streaming_stop(platf::frame_limiter_owner::rtsp);
#endif
        const session::shared_runtime_finalize_context_t finalize_context {
          .ignore_current_rtsp_teardown = true,
          .apply_deferred_config = false,
        };
#endif
        finalized_shared_runtime =
          session::finalize_shared_runtime_if_idle("rtsp_session_end", finalize_context);
      }

      session.display_power_guard.reset();
      BOOST_LOG(info) << "Session ended"sv;

      // Record session end in persistent history (fires exactly once, after join)
      session_history::end_session(session.history_uuid);

      if (last_rtsp_session && finalized_shared_runtime) {
        // Keep the cleanup tail externally observable while dropping the
        // protocol-specific owner so config's full activity predicate can
        // apply the deferred reload that this teardown just unblocked.
        session::cleanup_reservation_t cleanup_reservation;
        // The shared cleanup and history tail are complete. Drop this teardown
        // owner before the comprehensive config activity predicate runs so a
        // deferred reload is not blocked by the very teardown that proved idle.
        if (teardown_reserved) {
          teardown_sessions.fetch_sub(1, std::memory_order_acq_rel);
          teardown_reserved = false;
        }
        // Apply deferred config updates only after the session end is queued.
        // This prevents a deferred session_history_enabled=false reload from
        // disabling the writer before it records stream_ended/end_time_unix.
        config::maybe_apply_deferred();
      }
    }

    int start(session_t &session, const std::string &addr_string) {
      session.input = input::alloc(session.mail, session.config.guide_button, session.config.gcpersist);

      // Preserve each protocol's original startup bitrate choice. Runtime
      // bitrate changes update this atomic alongside the monitor metadata.
      const auto &monitor = session.config.monitor;
      const bool pyrowave_session = monitor.videoFormat == pyrowave::protocol::BITSTREAM_FORMAT;
      const auto pacing_bitrate_kbps = pyrowave_session ?
                                         (monitor.client_requested_bitrate > 0 ? monitor.client_requested_bitrate : monitor.bitrate) :
                                         (monitor.bitrate > 0 ? monitor.bitrate : monitor.client_requested_bitrate);
      session.video.pacing_bitrate_kbps.store(pacing_bitrate_kbps, std::memory_order_relaxed);

      session.broadcast_ref = broadcast.ref();
      if (!session.broadcast_ref) {
        return -1;
      }


#ifdef _WIN32
      const auto stream_gpu_model = platf::dxgi::current_display_adapter_name();
      {
        std::lock_guard lg {session.metadata_mutex};
        session.stream_gpu_model = stream_gpu_model;
      }
#endif

      // Insert this session into the session list
      {
        auto lg = session.broadcast_ref->sessions.lock();
        session.broadcast_ref->sessions->push_back(&session);
      }

      const rust_stream_session_config_t rust_config {
        .key = session.launch.key.data(),
        .iv = session.launch.iv.data(),
        .ping_payload = {session.launch.ping_payload.data(), session.launch.ping_payload.size()},
        .peer_address = {addr_string.data(), addr_string.size()},
        .connect_data = session.launch.connect_data,
        .control_protocol_type = session.config.controlProtocolType,
        .encryption_flags = session.config.encryptionFlagsEnabled,
        .ml_feature_flags = session.config.mlFeatureFlags,
        .audio_packet_duration = static_cast<std::uint32_t>(session.config.audio.packetDuration),
        .ping_timeout_ms = static_cast<std::uint32_t>(std::chrono::duration_cast<std::chrono::milliseconds>(config::stream.ping_timeout).count()),
        .peer_timeout_ms = static_cast<std::uint32_t>(config::get_control_peer_timeout().count()),
        .video = {
          .packet_size = session.config.packetsize,
          .min_required_fec_packets = session.config.minRequiredFecPackets,
          .framerate = monitor.framerate,
          .pyrowave = pyrowave_session,
          .fec_percentage = config::stream.fec_percentage,
          .pyrowave_critical_fec_percentage = config::stream.pyrowave_critical_fec_percentage,
          .max_batch_size_kb = config::stream.video_max_batch_size_kb,
          .pacing_batch_demand_limit = config::stream.pacing_batch_demand_limit,
          // PyroWave keeps its own pacing; the controller only serves ordinary video.
          .adaptive_pacing = config::stream.host_adaptive_pacing && !pyrowave_session,
          .pyrowave_peer_link_bps = monitor.pyrowave_peer_link_bps,
          .pyrowave_peer_pace_bps = monitor.pyrowave_peer_pace_bps,
          .route = video_route,
#ifdef __linux__
          .trace = [](const char *record, std::size_t length) {
            drm_timing_trace::writer().write({record, length});
          },
#else
          .trace = nullptr,
#endif
        },
      };
      session.rust.reset(rust_stream_session_new(session.broadcast_ref->rust, &rust_config, &session));

      if (!session.audio_disabled) {
        session.audioThread = std::thread {audioThread, &session};
      }
      session.videoThread = std::thread {videoThread, &session};

      session.state.store(state_e::RUNNING, std::memory_order_relaxed);

      // Record session in persistent history
      {
        session_history::session_metadata_t meta;
        meta.protocol = "rtsp";
        {
          std::lock_guard lg {session.metadata_mutex};
          meta.uuid = session.history_uuid;
          session.history_device_name = session.device_name;
          meta.client_name = session.history_device_name;
          meta.device_name = session.history_device_name;
          meta.stream_gpu_model = session.stream_gpu_model;
        }
        meta.app_name = proc::proc.get_last_run_app_name();
        meta.width = session.config.monitor.width;
        meta.height = session.config.monitor.height;
        meta.target_fps = session.stream_fps;
        meta.encoder_bitrate_kbps = session.config.monitor.bitrate;
        meta.requested_bitrate_kbps = session.config.monitor.client_requested_bitrate
                                        ? session.config.monitor.client_requested_bitrate
                                        : session.config.monitor.bitrate;
        meta.codec = std::string(video_format_name(session.config.monitor.videoFormat));
        meta.hdr = session.config.monitor.dynamicRange != 0 &&
                   !session.config.monitor.prefer_sdr_10bit &&
                   !session.config.monitor.force_sdr;
        meta.yuv444 = session.config.monitor.chromaSamplingType != 0;
        meta.audio_channels = session.audio_disabled ? 0 : session.config.audio.channels;
        meta.server_version = current_server_version();
        session_history::begin_session(meta);
      }

      // If this is the first session, invoke the platform callbacks
      const bool first_rtsp_session = ++running_sessions == 1;
      const bool first_frame_limiter_session =
        !session.secondary_game_client && ++frame_limiter_sessions == 1;
      host_stats::rtsp_session_started();
      if (first_rtsp_session || first_frame_limiter_session) {
#if defined(_WIN32) || defined(__linux__)
        if (first_frame_limiter_session) {
          // Apply the stream-owned limiter independently of application launch.
          std::optional<int> lossless_rtss_limit;
          const bool using_lossless_provider = session.config.lossless_scaling_framegen &&
                                               boost::iequals(session.config.frame_generation_provider, "lossless-scaling");
          if (using_lossless_provider) {
            if (session.config.lossless_scaling_rtss_limit && *session.config.lossless_scaling_rtss_limit > 0) {
              lossless_rtss_limit = session.config.lossless_scaling_rtss_limit;
            } else if (session.config.lossless_scaling_target_fps && *session.config.lossless_scaling_target_fps > 0) {
              int computed = (int) std::lround(*session.config.lossless_scaling_target_fps * 0.5);
              if (computed > 0) {
                lossless_rtss_limit = computed;
              }
            }
          }
          const auto policy = framegen::make_stream_start_policy({
            .fps = session.config.monitor.framerate,
            .display_refresh_millihz = session.client_display_refresh_millihz,
            .frame_generation_enabled = session.config.frame_generation_enabled,
            .gen1_framegen_fix = session.config.gen1_framegen_fix,
            .gen2_framegen_fix = session.config.gen2_framegen_fix,
            .lossless_scaling_framegen = session.config.lossless_scaling_framegen,
            .lossless_rtss_limit = lossless_rtss_limit,
            .frame_generation_provider = session.config.frame_generation_provider,
            .uses_virtual_display = session.virtual_display.active,
            .capture_mode = config::video.capture,
#ifdef _WIN32
            .auto_capture_uses_wgc = platf::dxgi::should_use_wgc_default(),
#else
            .auto_capture_uses_wgc = false,
#endif
            .auto_virtual_framegen_limiter = config::frame_limiter.virtual_display_limiter_enabled(),
            .virtual_display_refresh_multiplier = config::frame_limiter.fixed_virtual_display_refresh_multiplier(),
            .virtual_display_fixed_refresh_millihz = config::frame_limiter.fixed_virtual_display_refresh_millihz(session.config.monitor.vrr_low_latency),
          });
#ifdef _WIN32
          const bool defer_stream_start = platf::is_running_as_system() && !user_session_ready();
          if (defer_stream_start) {
            deferred_stream_start_t deferred {.policy = policy};
            defer_stream_start_actions(std::move(deferred));
            BOOST_LOG(info) << "Stream-start actions deferred until user session is ready.";
          } else {
            clear_deferred_stream_start_actions();
            platf::frame_limiter_streaming_start(
              platf::frame_limiter_owner::rtsp,
              policy
            );
            session::start_shared_platform_if_needed();
          }
#else
          const auto color_mode = session.config.monitor.dynamicRange != 0 &&
                                    !session.config.monitor.prefer_sdr_10bit &&
                                    !session.config.monitor.force_sdr ?
                                    platf::proton_color_mode::hdr :
                                  session.config.monitor.dynamicRange != 0 &&
                                    session.config.monitor.prefer_sdr_10bit &&
                                    !session.config.monitor.force_sdr ?
                                    platf::proton_color_mode::sdr10 :
                                    platf::proton_color_mode::sdr;
          const auto wayland_hdr_compatibility = platf::wayland_hdr_compatibility::resolve(
            config::video.dd.wayland_hdr_compatibility,
            platf::wayland_hdr_compatibility::selected_session_is_wayland(
              window_system == window_system_e::WAYLAND
            ),
            color_mode == platf::proton_color_mode::hdr
          );
          if (config::video.dd.wayland_hdr_compatibility && !wayland_hdr_compatibility.enabled) {
            if (color_mode == platf::proton_color_mode::sdr10) {
              BOOST_LOG(debug) << "Wayland HDR compatibility skipped: 10-bit SDR preferred.";
            } else if (session.config.monitor.force_sdr) {
              BOOST_LOG(debug) << "Wayland HDR compatibility skipped: HDR disabled by the final session/display policy.";
            } else if (wayland_hdr_compatibility.suppression_reason ==
                       platf::wayland_hdr_compatibility::suppression_reason_e::not_wayland) {
              BOOST_LOG(debug) << "Wayland HDR compatibility skipped: the active session is not Wayland.";
            } else {
              BOOST_LOG(debug) << "Wayland HDR compatibility skipped: session resolved to SDR.";
            }
          }
          platf::frame_limiter_streaming_start(
            platf::frame_limiter_owner::rtsp,
            policy,
            {.color_mode = color_mode,
             .wayland_hdr_compatibility = wayland_hdr_compatibility.enabled}
          );
          session::start_shared_platform_if_needed();
#endif
        }
        if (first_rtsp_session && !first_frame_limiter_session) {
#ifdef _WIN32
          if (platf::is_running_as_system() && !user_session_ready()) {
            defer_stream_start_actions({});
          } else {
            session::start_shared_platform_if_needed();
          }
#else
          session::start_shared_platform_if_needed();
#endif
        }
#else
        if (first_rtsp_session) {
          session::start_shared_platform_if_needed();
        }
#endif
#if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
        if (first_rtsp_session) {
          system_tray::update_tray_playing(proc::proc.get_last_run_app_name());
  #if defined(_WIN32)
          // Notify only when neither virtual-gamepad backend is installed and usable.
          try {
            if (!platf::is_vigem_installed(nullptr) && !platf::is_virtual_gamepad_driver_available()) {
              system_tray::update_tray_vigem_missing();
            }
          } catch (...) {
            // best-effort: ignore any unexpected errors while checking
          }
  #endif
        }
#endif
      }

      return 0;
    }

    std::shared_ptr<session_t> alloc(config_t &config, rtsp_stream::launch_session_t &launch_session) {
      auto session = std::make_shared<session_t>();

      auto mail = std::make_shared<safe::mail_raw_t>();

      session->shutdown_event = mail->event<bool>(mail::shutdown);
      session->launch_session_id = launch_session.id;
      session->display_power_guard = launch_session.display_power_guard;
      session->audio_context_guard = std::move(launch_session.audio_context_guard);
      session->device_name = launch_session.device_name;
      session->device_uuid = !launch_session.client_uuid.empty() ? launch_session.client_uuid : launch_session.unique_id;
      // Fresh history identifier per stream so each start/stop cycle produces
      // a distinct row in the session_history database.
      session->history_uuid = uuid_util::uuid_t::generate().string();

      session->config = config;
      session->config.gcpersist = launch_session.gcpersist;
      session->config.guide_button = launch_session.guide_button;
      session->stream_fps = session->config.monitor.framerate;
      session->client_display_refresh_millihz = launch_session.client_display_refresh_millihz;
      session->secondary_game_client = launch_session.secondary_game_client;
      session->remote_role = launch_session.role;
      session->app_window = !launch_session.desk_display.empty();
      if (session->app_window) {
        session->desk_client = launch_session.client_uuid;
        app_desk::session_started(session->desk_client);
        BOOST_LOG(info) << "Desk stream started for client " << session->desk_client;
      }
      // A desk has a producer of its own and hides the cursor there; only
      // shared-display sessions need the process-wide request.
      session->hide_cursor = launch_session.hide_cursor && launch_session.desk_display.empty();
      session->config.monitor.efficient = launch_session.efficient_encoding;
      session->config.monitor.quiet_idle = launch_session.quiet_idle;
      if (session->hide_cursor) video::add_cursor_hide_request(1);
      session->remote_role_generation = launch_session.role_generation;
      session->monitor_profile_uuid = launch_session.monitor_profile_uuid;
      session->exact_monitor_target = launch_session.exact_monitor_target;
      session->exact_target_hold = launch_session.exact_target_hold;
      if (session->exact_target_hold) {
        if (!remote_session::exact_target_still_valid(session->exact_target_hold)) throw std::runtime_error("The retained exact target is missing or its mode changed");
        session->config.monitor.capture_target_valid = [hold = session->exact_target_hold] { return remote_session::exact_target_still_valid(hold); };
      }
      if (session->exact_monitor_target && !session->exact_target_hold) return nullptr;
#if defined(_WIN32) || defined(__linux__)
      if (launch_session.role == remote_session::role_e::game) {
        const auto app = proc::proc.active_session_guard();
        const auto token = launch_session.normal_vdd_identity_token != 0 ?
                             launch_session.normal_vdd_identity_token :
                             app.normal_vdd_identity_token;
        const auto owner = launch_session.normal_vdd_identity_token != 0 ?
                             (launch_session.normal_vdd_owner_uuid.empty() ? session->device_uuid : launch_session.normal_vdd_owner_uuid) :
                             app.client_uuid;
        if (token != 0) {
          session->normal_display_capture = remote_display_topology::instance().retain_normal_game_capture(owner, token);
          if (!session->normal_display_capture) {
            throw std::runtime_error("The app's display ownership ended before capture could start");
          }
        } else if (remote_display_topology::instance().normal_game_capture_draining()) {
          throw std::runtime_error("The previous app's display is still being released");
        }
      }
#endif
      session->input_only = launch_session.role == remote_session::role_e::input;
      session->audio_disabled = !remote_session::uses_audio(
        launch_session.role,
        config::video.remote_monitor_mute_audio
      );
      session->config.monitor.input_only = session->input_only;
      const auto capture_plan = remote_session::capture_plan(launch_session.role, launch_session.remote_capture_output);
      switch (capture_plan.source) {
        case remote_session::capture_source_e::synthetic_black:
          session->config.monitor.capture_source = video::capture_source_e::synthetic_black;
          session->config.monitor.capture_output.reset();
          break;
        case remote_session::capture_source_e::exact_output:
          session->config.monitor.capture_source = video::capture_source_e::exact_output;
          session->config.monitor.capture_output = capture_plan.output;
          break;
        case remote_session::capture_source_e::invalid:
          throw std::runtime_error("Remote Monitor launch is missing its exact capture output");
        case remote_session::capture_source_e::active_output:
          session->config.monitor.capture_source = video::capture_source_e::active_output;
          session->config.monitor.capture_output.reset();
          break;
      }
      if (!launch_session.desk_display.empty()) {
        // Desk session: the client's private display, captured like any
        // monitor but on a producer of its own, without audio or host cursor.
        session->config.monitor.capture_source = video::capture_source_e::exact_output;
        session->config.monitor.capture_output = launch_session.desk_display;
        session->config.monitor.hide_cursor = true;
        session->config.monitor.desk_client = launch_session.client_uuid;
        session->audio_disabled = !launch_session.desk_audio;
      }
      BOOST_LOG(info) << "Session capture source: role=" << static_cast<int>(launch_session.role)
                      << " source=" << static_cast<int>(session->config.monitor.capture_source)
                      << " output='" << session->config.monitor.capture_output.value_or(std::string {}) << "'.";

#if defined(_WIN32) || defined(__linux__)
      session->virtual_display.active = launch_session.virtual_display;
#endif
#ifdef _WIN32
      session->virtual_display.guid_bytes = launch_session.virtual_display_guid_bytes;
      if (session->virtual_display.active) {
        VDISPLAY::setWatchdogFeedingEnabled(true);
      }
#endif

      session->launch = {launch_session.gcm_key, launch_session.iv, launch_session.av_ping_payload, launch_session.control_connect_data};
      session->control.feedback_queue = mail->queue<platf::gamepad_feedback_msg_t>(mail::gamepad_feedback, platf::GAMEPAD_FEEDBACK_QUEUE_CAPACITY, false);
      session->control.hdr_queue = mail->event<video::hdr_info_t>(mail::hdr);

      session->video.idr_events = mail->event<bool>(mail::idr);
      session->video.invalidate_ref_frames_events = mail->event<std::pair<int64_t, int64_t>>(mail::invalidate_ref_frames);
      session->video.bitrate_events = mail->event<int>(mail::dynamic_bitrate);
      session->video.desk_resize_events = mail->event<std::pair<int, int>>(mail::desk_resize);
      if (config.encryptionFlagsEnabled & SS_ENC_VIDEO) {
        BOOST_LOG(info) << "Video encryption enabled"sv;
      }

      session->state.store(state_e::STOPPED, std::memory_order_relaxed);

      session->mail = std::move(mail);

      return session;
    }
  }  // namespace session
}  // namespace stream
