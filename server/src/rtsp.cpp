/**
 * @file src/rtsp.cpp
 * @brief Definitions for RTSP streaming.
 */
// moonlight-common-c uses C11 atomics; in C++ this header pulls in <atomic>, which can't be included with C linkage
#include <stdatomic.h>

extern "C" {
#include <moonlight-common-c/src/Limelight-internal.h>
}

// standard includes
#include <array>
#include <mutex>
#include <set>
#include <thread>
#include <type_traits>
#include <unordered_map>
#include <unordered_set>
#include <utility>

// lib includes
#include <boost/asio/ip/address.hpp>
#ifdef _WIN32
  #include <sddl.h>
  #include <windows.h>
#endif

// local includes
#include "config.h"
#include "host_stream_control.h"
#include "globals.h"
#include "input.h"
#include "logging.h"
#include "network.h"
#include "nvhttp.h"
#include "pyrowave_protocol.h"
#include "pyrowave_bandwidth.h"
#if defined(_WIN32)
  #include "platform/windows/misc.h"
#elif defined(__linux__)
  #include "platform/linux/routed_link.h"
#endif
#include "hardware_metrics_session.h"
#include "rtsp.h"
#include "rtsp_pending_policy.h"
#include "rust.h"
#include "stream.h"
#include "sync.h"
#include "thread_pool.h"
#include "video.h"

using namespace std::literals;

#ifdef _WIN32
namespace {
  constexpr wchar_t kVulkanHdrLayerGlobalActiveEventName[] = L"Global\\SunshineVirtualHdrActive";
  constexpr wchar_t kVulkanHdrLayerLocalActiveEventName[] = L"Local\\SunshineVirtualHdrActive";

  std::mutex g_vulkan_hdr_layer_event_mutex;
  HANDLE g_vulkan_hdr_layer_global_event = nullptr;
  HANDLE g_vulkan_hdr_layer_local_event = nullptr;

  HANDLE create_vulkan_hdr_active_event(const wchar_t *name) {
    PSECURITY_DESCRIPTOR security_descriptor = nullptr;
    SECURITY_ATTRIBUTES security_attributes {};
    security_attributes.nLength = sizeof(security_attributes);
    security_attributes.bInheritHandle = FALSE;

    SECURITY_ATTRIBUTES *security_attributes_ptr = nullptr;
    if (ConvertStringSecurityDescriptorToSecurityDescriptorW(
          L"D:P(A;;GA;;;WD)",
          SDDL_REVISION_1,
          &security_descriptor,
          nullptr
        )) {
      security_attributes.lpSecurityDescriptor = security_descriptor;
      security_attributes_ptr = &security_attributes;
    }

    HANDLE event = CreateEventW(security_attributes_ptr, TRUE, FALSE, name);
    if (security_descriptor) {
      LocalFree(security_descriptor);
    }
    return event;
  }

  void ensure_vulkan_hdr_active_events() {
    if (!g_vulkan_hdr_layer_global_event) {
      g_vulkan_hdr_layer_global_event = create_vulkan_hdr_active_event(kVulkanHdrLayerGlobalActiveEventName);
    }
    if (!g_vulkan_hdr_layer_local_event) {
      g_vulkan_hdr_layer_local_event = create_vulkan_hdr_active_event(kVulkanHdrLayerLocalActiveEventName);
    }
  }

  void set_vulkan_hdr_layer_streaming_active(bool active) {
    std::scoped_lock lock {g_vulkan_hdr_layer_event_mutex};
    ensure_vulkan_hdr_active_events();

    bool signaled = false;
    for (HANDLE event : {g_vulkan_hdr_layer_global_event, g_vulkan_hdr_layer_local_event}) {
      if (!event) {
        continue;
      }
      if (active) {
        signaled = SetEvent(event) || signaled;
      } else {
        signaled = ResetEvent(event) || signaled;
      }
    }

    if (active && !signaled) {
      BOOST_LOG(warning) << "Failed to signal Vulkan HDR layer streaming state.";
    }
  }
}  // namespace
#endif

namespace rtsp_stream {
  void apply_rtx_hdr_stream_policy(video::config_t &config) {
    // Keep the stream in a TrueHDR-capable HDR pipeline for the whole session. The
    // per-frame RTX HDR runtime still bypasses conversion while the foreground is
    // desktop or any non-matching app, so we can turn RTX HDR off without changing
    // WGC capture format or reinitializing the encoder.
    // PyroWave runs TrueHDR on its own conversion device on both platforms.
    config.rtx_hdr_active = config::runtime_config_override_enabled("rtx_hdr") &&
                            config::video.rtx_hdr.enabled &&
#if !defined(SUNSHINE_ENABLE_NV_TRUEHDR)
                            config.videoFormat != pyrowave::protocol::BITSTREAM_FORMAT &&
#endif
                            config.dynamicRange > 0 &&
                            !config.prefer_sdr_10bit &&
                            !config.force_sdr;
    config.rtx_hdr_peak_nits = std::clamp(config::video.rtx_hdr.peak_brightness, 400, 2000);
  }

  bool activates_vulkan_hdr_layer_for_stream(const video::config_t &config) {
    return config.dynamicRange != 0 && !config.prefer_sdr_10bit && !config.force_sdr;
  }

  std::shared_ptr<launch_session_t> make_startup_launch_session_snapshot(const launch_session_t &source) {
    auto snapshot = std::make_shared<launch_session_t>();

    // Queued metadata must not retain runtime resources after cancellation.
    // The admitted worker acquires those holds from the still-pending record
    // under pending_launches_mutex before allocation.
    snapshot->id = source.id;
    snapshot->role = source.role;
    snapshot->role_generation = source.role_generation;
    snapshot->monitor_profile_uuid = source.monitor_profile_uuid;
    snapshot->exact_monitor_target = source.exact_monitor_target;
    snapshot->remote_capture_output = source.remote_capture_output;
    snapshot->desk_display = source.desk_display;
    snapshot->desk_audio = source.desk_audio;
    snapshot->hide_cursor = source.hide_cursor;
    snapshot->efficient_encoding = source.efficient_encoding;
    snapshot->quiet_idle = source.quiet_idle;
    snapshot->rtsp_source_address = source.rtsp_source_address;
    snapshot->gcm_key = source.gcm_key;
    snapshot->iv = source.iv;
    snapshot->av_ping_payload = source.av_ping_payload;
    snapshot->control_connect_data = source.control_connect_data;
    snapshot->unique_id = source.unique_id;
    snapshot->client_uuid = source.client_uuid;
    snapshot->client_name = source.client_name;
    snapshot->guide_button = source.guide_button;
    snapshot->secondary_game_client = source.secondary_game_client;
    snapshot->device_name = source.device_name;
    snapshot->client_display_mode_override = source.client_display_mode_override;
    snapshot->client_display_refresh_millihz = source.client_display_refresh_millihz;
    snapshot->enable_hdr = source.enable_hdr;
    snapshot->prefer_sdr_10bit = source.prefer_sdr_10bit;
    snapshot->force_sdr = source.force_sdr;
    snapshot->client_vrr_requested = source.client_vrr_requested;
    snapshot->virtual_display = source.virtual_display;
    snapshot->normal_vdd_identity_token = source.normal_vdd_identity_token;
    snapshot->normal_vdd_owner_uuid = source.normal_vdd_owner_uuid;
    snapshot->virtual_display_guid_bytes = source.virtual_display_guid_bytes;
    snapshot->gen1_framegen_fix = source.gen1_framegen_fix;
    snapshot->gen2_framegen_fix = source.gen2_framegen_fix;
    snapshot->frame_generation_enabled = source.frame_generation_enabled;
    snapshot->lossless_scaling_framegen = source.lossless_scaling_framegen;
    snapshot->framegen_refresh_rate = source.framegen_refresh_rate;
    snapshot->framegen_refresh_millihz = source.framegen_refresh_millihz;
    snapshot->framegen_refresh_multiplier = source.framegen_refresh_multiplier;
    snapshot->framegen_fixed_refresh = source.framegen_fixed_refresh;
    snapshot->frame_generation_provider = source.frame_generation_provider;
    snapshot->lossless_scaling_target_fps = source.lossless_scaling_target_fps;
    snapshot->lossless_scaling_rtss_limit = source.lossless_scaling_rtss_limit;

    return snapshot;
  }

  class rtsp_server_t {
  public:
    // Normal shutdown synchronously clears sessions while all cross-translation-unit
    // lifecycle state is alive. Namespace-global destruction must never re-enter
    // that state because destruction order relative to nvhttp/stream is unspecified.
    ~rtsp_server_t() = default;

    void start_startup_pool() {
      startup_pool.start(1);
    }

    template<class Function>
    void run_startup(Function &&fn, host_stream_control::ticket_t ticket = host_stream_control::request_ticket()) {
      if (stopping.load(std::memory_order_acquire)) {
        throw std::runtime_error("RTSP server is stopping");
      }

      startup_tasks.submit_with_ticket(ticket, [this](auto task) {
        startup_pool.push(std::move(task));
      }, std::forward<Function>(fn), [this] {
        finish_startup();
      });
    }

    void finish_startup() {
      stream::session::cleanup_reservation_t cleanup_reservation;
      std::unique_lock<std::mutex> lifecycle_lock(nvhttp::stream_lifecycle_mutex());

      std::optional<std::array<std::uint8_t, 16>> virtual_display_guid_bytes;
      if (const auto pending = any_pending_launch()) {
        virtual_display_guid_bytes = pending->virtual_display_guid_bytes;
      } else {
        virtual_display_guid_bytes = abandoned_startup_virtual_display_guid_bytes;
      }
      const stream::session::shared_runtime_finalize_context_t finalize_context {
        .virtual_display_guid_bytes = virtual_display_guid_bytes,
      };
      (void) stream::session::finalize_shared_runtime_if_idle(
        "rtsp_startup_finished",
        finalize_context
      );
      if (startup_count() == 0) {
        abandoned_startup_virtual_display_guid_bytes.reset();
      }
    }

    int startup_count() const {
      return startup_tasks.count();
    }

    /**
     * @brief Launch a new streaming session.
     * @note If the client does not begin streaming within the ping_timeout,
     *       the session will be discarded.
     * @param launch_session Streaming session information.
     */
    bool session_raise(std::shared_ptr<launch_session_t> launch_session) {
      host_stream_control::activity_guard_t activity;
      if (!activity) return false;
      if (!launch_session || launch_session->id == 0) return false;
      // Function arguments may move the session before the map key is read.
      const auto launch_session_id = launch_session->id;
      const auto expires_at = std::chrono::steady_clock::now() + config::stream.ping_timeout;
      bool accepted = false;
      std::vector<std::shared_ptr<launch_session_t>> expired;
      {
        std::lock_guard lock {pending_launches_mutex};
        expire_pending_locked(std::chrono::steady_clock::now(), &expired);
        if (pending_launches.size() >= remote_session::max_client_vdds * 2) {
          BOOST_LOG(error) << "RTSP pending-launch registry is full; refusing launch " << launch_session_id;
        } else if (pending_launches.contains(launch_session_id)) {
          BOOST_LOG(error) << "RTSP pending-launch ID collision for " << launch_session_id;
        } else if (!launch_session->rtsp_encrypted && std::any_of(pending_launches.begin(), pending_launches.end(), [&launch_session](const auto &entry) {
                     return !entry.second.session->rtsp_encrypted && entry.second.source_address == launch_session->rtsp_source_address;
                   })) {
          plaintext_route_warning = "Plaintext RTSP has more than one pending launch for one source address; rejecting the new launch.";
          BOOST_LOG(error) << plaintext_route_warning;
        } else {
          pending_launches.emplace(launch_session_id, pending_launch_t {std::move(launch_session), expires_at});
          accepted = true;
        }
      }
      notify_expired_pending(expired);
      if (accepted) {
        set_pending_vulkan_hdr_layer_stream(pending_hdr_active());
      }
      return accepted;
    }

    std::string plaintext_warning() {
      std::lock_guard lock {pending_launches_mutex};
      return plaintext_route_warning;
    }

    /**
     * @brief Clear state for the oldest launch session.
     * @param launch_session_id The ID of the session to clear.
     */
    // Socket/route candidates can retain a launch object after map removal.
    // Retire its resources explicitly, without destroying them under the map
    // mutex. Copying into an admitted startup uses the same mutex.
    void release_pending_runtime_holds(const std::shared_ptr<launch_session_t> &pending) {
      std::shared_ptr<void> audio_hold, power_hold, target_hold;
      {
        std::lock_guard lock {pending_launches_mutex};
        audio_hold = std::move(pending->audio_context_guard);
        power_hold = std::move(pending->display_power_guard);
        target_hold = std::move(pending->exact_target_hold);
      }
    }

    bool retain_pending_runtime_holds(const std::shared_ptr<launch_session_t> &snapshot) {
      std::lock_guard lock {pending_launches_mutex};
      const auto it = pending_launches.find(snapshot->id);
      if (it == pending_launches.end() || it->second.session->unique_id != snapshot->unique_id) return false;
      snapshot->audio_context_guard = it->second.session->audio_context_guard;
      snapshot->display_power_guard = it->second.session->display_power_guard;
      snapshot->exact_target_hold = it->second.session->exact_target_hold;
      return true;
    }

    // Caller holds the lifecycle gate, so startup either failed pending
    // admission or published its session before this check.
    void reconcile_abandoned_monitor_locked(const std::shared_ptr<launch_session_t> &pending) {
      if (pending && pending->role == remote_session::role_e::monitor && !pending->client_uuid.empty() &&
          !pending->monitor_stream_published) {
        remote_session::notify_monitor_transport_lost(pending->client_uuid, pending->role_generation);
      }
    }

    // Caller holds the lifecycle gate. Retire only the same unpublished
    // monitor launch whose start returned before control registration.
    void retire_failed_monitor_start_locked(const std::shared_ptr<launch_session_t> &expected) {
      if (!expected || expected->role != remote_session::role_e::monitor) return;
      std::shared_ptr<launch_session_t> retired;
      {
        std::lock_guard lock {pending_launches_mutex};
        const auto it = pending_launches.find(expected->id);
        if (it == pending_launches.end()) return;
        const auto &pending = it->second.session;
        if (pending->unique_id != expected->unique_id || pending->client_uuid != expected->client_uuid ||
            pending->role != expected->role || pending->role_generation != expected->role_generation ||
            pending->monitor_stream_published) return;
        retired = std::move(it->second.session);
        pending_launches.erase(it);
      }
      release_pending_runtime_holds(retired);
      reconcile_abandoned_monitor_locked(retired);
      abandoned_startup_virtual_display_guid_bytes = retired->virtual_display_guid_bytes;
    }

    void retry_abandoned_monitor(const std::shared_ptr<launch_session_t> &pending) {
      if (stopping.load(std::memory_order_acquire)) return;
      startup_pool.pushDelayed([this, pending] {
        if (!stopping.load(std::memory_order_acquire)) reconcile_abandoned_monitor(pending);
      }, std::chrono::milliseconds(100));
    }

    // An expired launch may already have a startup worker. Queue its
    // reconciliation behind the lifecycle gate instead of racing startup.
    void reconcile_abandoned_monitor(const std::shared_ptr<launch_session_t> &pending) {
      if (!pending || pending->role != remote_session::role_e::monitor || pending->client_uuid.empty()) return;
      try {
        // Some expiry checks are called while the lifecycle gate is already
        // held. Dispatch the startup submission through the startup pool so its
        // failure finalizer cannot synchronously reacquire that same gate.
        startup_pool.push([this, pending] {
          try {
            run_startup([this, pending](bool admitted) {
              if (!admitted) {
                // A failed terminal action can invalidate the queued ticket
                // without reaching monitor shutdown. Retain the reconciliation
                // and retry once the host admission epoch has reopened.
                retry_abandoned_monitor(pending);
                return;
              }
              std::unique_lock<std::mutex> lifecycle_lock(nvhttp::stream_lifecycle_mutex());
              reconcile_abandoned_monitor_locked(pending);
            });
          } catch (const std::exception &ex) {
            BOOST_LOG(warning) << "Could not queue abandoned Remote Monitor reconciliation: " << ex.what();
          }
        });
      } catch (const std::exception &ex) {
        BOOST_LOG(warning) << "Could not queue abandoned Remote Monitor reconciliation: " << ex.what();
      }
    }

    void session_clear(uint32_t launch_session_id) {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      stream::session::cleanup_reservation_t cleanup_reservation;
      std::unique_lock<std::mutex> lifecycle_lock(nvhttp::stream_lifecycle_mutex());
      if (const auto cleared = take_pending_launch(launch_session_id)) {
          release_pending_runtime_holds(cleared);
          if (cleared->role == remote_session::role_e::monitor && !cleared->client_uuid.empty()) {
            reconcile_abandoned_monitor_locked(cleared);
          }
          abandoned_startup_virtual_display_guid_bytes = cleared->virtual_display_guid_bytes;
          set_pending_vulkan_hdr_layer_stream(pending_hdr_active());
          const stream::session::shared_runtime_finalize_context_t finalize_context {
            .virtual_display_guid_bytes = cleared->virtual_display_guid_bytes,
          };
          (void) stream::session::finalize_shared_runtime_if_idle(
            "rtsp_launch_attached",
            finalize_context
          );
          if (startup_count() == 0) {
            abandoned_startup_virtual_display_guid_bytes.reset();
          }
      }
    }

    void cancel_pending_launch(std::string_view reason) {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      stream::session::cleanup_reservation_t cleanup_reservation;
      std::unique_lock<std::mutex> lifecycle_lock(nvhttp::stream_lifecycle_mutex());
      const auto discarded = take_all_pending_launches();
      for (const auto &launch_session : discarded) {
        release_pending_runtime_holds(launch_session);
        if (launch_session->role == remote_session::role_e::monitor && !launch_session->client_uuid.empty()) {
          reconcile_abandoned_monitor_locked(launch_session);
        }
        if (launch_session->role == remote_session::role_e::input) {
          nvhttp::notify_remote_input_transport_lost(launch_session->client_uuid, launch_session->role_generation);
        }
        abandoned_startup_virtual_display_guid_bytes = launch_session->virtual_display_guid_bytes;
        const stream::session::shared_runtime_finalize_context_t finalize_context {
          .virtual_display_guid_bytes = launch_session->virtual_display_guid_bytes,
        };
        (void) stream::session::finalize_shared_runtime_if_idle(reason, finalize_context);
      }
      set_pending_vulkan_hdr_layer_stream(false);
      if (startup_count() == 0) {
        abandoned_startup_virtual_display_guid_bytes.reset();
      }
    }

    /**
     * @brief Get the number of active sessions.
     * @return Count of active sessions.
     */
    int session_count() {
      auto lg = _session_state.lock();
      return static_cast<int>(_session_state->sessions.size());
    }

    bool has_pending_launch_or_startup(bool expire_pending = true) {
      if (expire_pending) {
        return has_pending_launches() || startup_count() > 0;
      }
      // Cleanup callers need a conservative snapshot without reentering
      // ownership callbacks through pending-launch expiry.
      std::lock_guard lock {pending_launches_mutex};
      return !pending_launches.empty() || startup_count() > 0;
    }

    struct pending_launch_t {
      std::shared_ptr<launch_session_t> session;
      std::chrono::steady_clock::time_point expires_at;
      std::string source_address;
      pending_launch_t(std::shared_ptr<launch_session_t> launch_session, std::chrono::steady_clock::time_point expires):
          session(std::move(launch_session)), expires_at(expires), source_address(session->rtsp_source_address) {}
    };

    struct route_candidates_t {
      std::shared_ptr<launch_session_t> plaintext;
      std::vector<std::shared_ptr<launch_session_t>> encrypted;
    };

    route_candidates_t route_candidates(std::string_view address) {
      host_stream_control::activity_guard_t activity;
      if (!activity) return {};
      std::vector<std::shared_ptr<launch_session_t>> expired;
      route_candidates_t result;
      {
        std::lock_guard lock {pending_launches_mutex};
        expire_pending_locked(std::chrono::steady_clock::now(), &expired);
        for (const auto &[id, pending] : pending_launches) {
          if (pending.session->rtsp_encrypted) {
            result.encrypted.push_back(pending.session);
          } else if (pending.source_address == address) {
            if (result.plaintext) {
              plaintext_route_warning = "Plaintext RTSP source-address routing became ambiguous; rejecting transport.";
              BOOST_LOG(error) << plaintext_route_warning;
              result = {};
              break;
            }
            result.plaintext = pending.session;
          }
        }
      }
      notify_expired_pending(expired);
      return result;
    }

    void expire_pending_locked(std::chrono::steady_clock::time_point now, std::vector<std::shared_ptr<launch_session_t>> *expired = nullptr) {
      for (auto it = pending_launches.begin(); it != pending_launches.end();) {
        if (it->second.expires_at <= now) {
          if (expired) expired->push_back(std::move(it->second.session));
          it = pending_launches.erase(it);
        } else {
          ++it;
        }
      }
    }

    void notify_expired_pending(const std::vector<std::shared_ptr<launch_session_t>> &expired) {
      std::vector<pending_policy::pending_owner_t> owners;
      owners.reserve(expired.size());
      for (const auto &launch_session : expired) {
        if (!launch_session) continue;
        release_pending_runtime_holds(launch_session);
        reconcile_abandoned_monitor(launch_session);
        BOOST_LOG(warning) << "RTSP pending launch expired: " << launch_session->id << " client=" << launch_session->client_uuid;
        owners.push_back({.role = launch_session->role, .client_uuid = launch_session->client_uuid, .generation = launch_session->role_generation});
      }
      for (const auto &owner : pending_policy::expired_remote_input_owners(owners)) {
        nvhttp::notify_remote_input_transport_lost(owner.client_uuid, owner.generation);
      }
      if (!expired.empty()) set_pending_vulkan_hdr_layer_stream(pending_hdr_active());
    }

    void expire_pending() {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      std::vector<std::shared_ptr<launch_session_t>> expired;
      {
        std::lock_guard lock {pending_launches_mutex};
        expire_pending_locked(std::chrono::steady_clock::now(), &expired);
      }
      notify_expired_pending(expired);
    }

    std::shared_ptr<launch_session_t> any_pending_launch() {
      expire_pending();
      std::lock_guard lock {pending_launches_mutex};
      return pending_launches.empty() ? nullptr : pending_launches.begin()->second.session;
    }

    std::shared_ptr<launch_session_t> pending_launch(std::uint32_t id) {
      expire_pending();
      std::lock_guard lock {pending_launches_mutex};
      const auto it = pending_launches.find(id);
      return it == pending_launches.end() ? nullptr : it->second.session;
    }

    std::shared_ptr<launch_session_t> take_pending_launch(std::uint32_t id) {
      std::lock_guard lock {pending_launches_mutex};
      const auto it = pending_launches.find(id);
      if (it == pending_launches.end()) return {};
      auto session = std::move(it->second.session);
      pending_launches.erase(it);
      return session;
    }

    std::vector<std::shared_ptr<launch_session_t>> take_all_pending_launches() {
      std::lock_guard lock {pending_launches_mutex};
      std::vector<std::shared_ptr<launch_session_t>> sessions;
      for (auto &[id, pending] : pending_launches) sessions.push_back(std::move(pending.session));
      pending_launches.clear();
      return sessions;
    }

    bool has_pending_launches() {
      expire_pending();
      std::lock_guard lock {pending_launches_mutex};
      return !pending_launches.empty();
    }

    bool pending_hdr_active() {
      std::lock_guard lock {pending_launches_mutex};
      return std::any_of(pending_launches.begin(), pending_launches.end(), [](const auto &entry) {
        return effective_hdr_requested(*entry.second.session);
      });
    }

    bool vulkan_hdr_layer_active_locked() {
      return config::video.dd.vulkan_hdr_layer &&
             (_session_state->vulkan_hdr_layer_pending_stream || !_session_state->vulkan_hdr_layer_sessions.empty());
    }

    void set_pending_vulkan_hdr_layer_stream(bool active) {
      [[maybe_unused]] bool vulkan_hdr_layer_active = false;
      {
        auto lg = _session_state.lock();
        _session_state->vulkan_hdr_layer_pending_stream = active;
        vulkan_hdr_layer_active = vulkan_hdr_layer_active_locked();
      }
#ifdef _WIN32
      set_vulkan_hdr_layer_streaming_active(vulkan_hdr_layer_active);
#endif
    }

    /**
     * @brief Clear launch sessions.
     * @param all If true, clear all sessions. Otherwise, only clear timed out and stopped sessions.
     * @examples
     * clear(false);
     * @examples_end
     */
    void clear(bool all = true, bool preserve_pending_launch = false) {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      if (all && !preserve_pending_launch) {
        cancel_pending_launch("rtsp_sessions_terminated");
      }

      // Collect sessions to stop/join first while holding the set lock,
      // but perform the potentially blocking join() outside of the lock to
      // avoid deadlocks. Each join serializes only its final ownership change.
      std::vector<std::shared_ptr<stream::session_t>> to_cleanup;
      [[maybe_unused]] bool vulkan_hdr_layer_active = false;

      {
        auto lg = _session_state.lock();

        for (auto i = _session_state->sessions.begin(); i != _session_state->sessions.end();) {
          auto &slot = *(*i);
          if (all || stream::session::state(slot) == stream::session::state_e::STOPPING) {
            // Make a copy to operate on after releasing the lock
            auto session = *i;
            to_cleanup.emplace_back(session);

            // Remove from the active set now so counts reflect pending removal
            _session_state->client_uuids.erase(session.get());
            _session_state->vulkan_hdr_layer_sessions.erase(session.get());
            i = _session_state->sessions.erase(i);
          } else {
            ++i;
          }
        }
        if (all) {
          _session_state->vulkan_hdr_layer_pending_stream = false;
        }
        vulkan_hdr_layer_active = vulkan_hdr_layer_active_locked();
      }
#ifdef _WIN32
      set_vulkan_hdr_layer_streaming_active(vulkan_hdr_layer_active);
#endif

      // Stop and join outside the lock
      for (auto &slot : to_cleanup) {
        stream::session::stop(*slot);
        stream::session::join(*slot);
      }
    }

    /**
     * @brief Removes the provided session from the set of sessions.
     * @param session The session to remove.
     */
    void remove(const std::shared_ptr<stream::session_t> &session) {
      [[maybe_unused]] bool vulkan_hdr_layer_active = false;
      {
        auto lg = _session_state.lock();
        _session_state->sessions.erase(session);
        _session_state->client_uuids.erase(session.get());
        _session_state->vulkan_hdr_layer_sessions.erase(session.get());
        vulkan_hdr_layer_active = vulkan_hdr_layer_active_locked();
      }
#ifdef _WIN32
      set_vulkan_hdr_layer_streaming_active(vulkan_hdr_layer_active);
#endif
    }

    /**
     * @brief Inserts the provided session into the set of sessions.
     * @param session The session to insert.
     */
    void insert(const std::shared_ptr<stream::session_t> &session, const std::string &client_uuid, bool hdr_enabled) {
      const bool has_uuid = !client_uuid.empty();
      [[maybe_unused]] bool vulkan_hdr_layer_active = false;
      {
        auto lg = _session_state.lock();
        _session_state->sessions.emplace(session);
        if (has_uuid) {
          _session_state->client_uuids[session.get()] = client_uuid;
        } else {
          _session_state->client_uuids.erase(session.get());
        }
        if (hdr_enabled) {
          _session_state->vulkan_hdr_layer_sessions.emplace(session.get());
        } else {
          _session_state->vulkan_hdr_layer_sessions.erase(session.get());
        }
        _session_state->vulkan_hdr_layer_pending_stream = false;
        vulkan_hdr_layer_active = vulkan_hdr_layer_active_locked();
      }
#ifdef _WIN32
      set_vulkan_hdr_layer_streaming_active(vulkan_hdr_layer_active);
#endif
      if (has_uuid) {
        nvhttp::mark_client_last_seen(client_uuid);
      }
      BOOST_LOG(info) << "New streaming session started [active sessions: "sv << _session_state->sessions.size() << ']';
    }

    bool has_running_video_for_client(std::string_view client_uuid) {
      auto lg = _session_state.lock();
      return hardware_metrics::has_running_video_for_client(
        _session_state->sessions,
        _session_state->client_uuids,
        client_uuid,
        [](const auto &session) {
          return stream::session::has_running_video(session);
        }
      );
    }

    std::list<std::string> get_all_client_uuids() {
      std::list<std::string> out;
      auto lg = _session_state.lock();
      for (const auto &[_, uuid] : _session_state->client_uuids) {
        if (!uuid.empty()) {
          out.push_back(uuid);
        }
      }
      return out;
    }

    client_disconnect_result_t disconnect_client(const std::string &client_uuid, const bool graceful) {
      host_stream_control::activity_guard_t activity;
      if (!activity) return {};
      if (client_uuid.empty()) {
        return {};
      }

      std::vector<std::shared_ptr<stream::session_t>> to_cleanup;
      bool removed_pending = false;
      std::vector<std::shared_ptr<launch_session_t>> removed_pending_sessions;
      client_disconnect_result_t result;
      [[maybe_unused]] bool vulkan_hdr_layer_active = false;
      {
        std::lock_guard lock {pending_launches_mutex};
        for (auto it = pending_launches.begin(); it != pending_launches.end();) {
          if (it->second.session->client_uuid == client_uuid) {
            result.pending_roles.push_back(it->second.session->role);
            result.pending_generations.push_back(it->second.session->role_generation);
            removed_pending_sessions.push_back(it->second.session);
            it = pending_launches.erase(it);
            removed_pending = true;
          } else {
            ++it;
          }
        }
      }
      for (const auto &pending : removed_pending_sessions) release_pending_runtime_holds(pending);
      {
        auto lg = _session_state.lock();
        for (auto i = _session_state->sessions.begin(); i != _session_state->sessions.end();) {
          auto session = *i;
          const auto it_uuid = _session_state->client_uuids.find(session.get());
          if (it_uuid != _session_state->client_uuids.end() && it_uuid->second == client_uuid) {
            to_cleanup.emplace_back(session);
            _session_state->client_uuids.erase(session.get());
            _session_state->vulkan_hdr_layer_sessions.erase(session.get());
            i = _session_state->sessions.erase(i);
          } else {
            ++i;
          }
        }
        vulkan_hdr_layer_active = vulkan_hdr_layer_active_locked();
      }
#ifdef _WIN32
      set_vulkan_hdr_layer_streaming_active(vulkan_hdr_layer_active);
#endif

      for (auto &slot : to_cleanup) {
        stream::session::mark_client_disconnected(*slot);
        if (graceful) {
          stream::session::graceful_stop(*slot);
        } else {
          stream::session::stop(*slot);
        }
        stream::session::join(*slot);
      }
      for (const auto &pending : removed_pending_sessions) reconcile_abandoned_monitor(pending);

      if (!to_cleanup.empty()) {
        nvhttp::mark_client_last_seen(client_uuid);
      }
      result.disconnected = removed_pending || !to_cleanup.empty();
      return result;
    }

    bool disconnect_remote_role(
      const std::string_view client_uuid,
      const remote_session::role_e role,
      const std::optional<std::uint64_t> generation,
      const bool lifecycle_lock_held = false
    ) {
      host_stream_control::activity_guard_t activity;
      if (!activity) return false;
      std::vector<std::shared_ptr<stream::session_t>> to_cleanup;
      bool removed_pending = false;
      std::vector<std::shared_ptr<launch_session_t>> removed_pending_sessions;
      std::optional<std::array<std::uint8_t, 16>> removed_pending_virtual_display_guid_bytes;
      [[maybe_unused]] bool vulkan_hdr_layer_active = false;
      {
        std::lock_guard lock {pending_launches_mutex};
        for (auto it = pending_launches.begin(); it != pending_launches.end();) {
          const auto &pending = it->second.session;
          const bool all_clients = client_uuid.empty();
          if (pending_policy::disconnect_scope_matches(pending->role, role, pending->client_uuid == client_uuid, all_clients) &&
              (!generation || pending->role_generation == *generation)) {
            if (std::any_of(
                  pending->virtual_display_guid_bytes.begin(),
                  pending->virtual_display_guid_bytes.end(),
                  [](const std::uint8_t byte) { return byte != 0; }
                )) {
              removed_pending_virtual_display_guid_bytes = pending->virtual_display_guid_bytes;
            }
            removed_pending_sessions.push_back(it->second.session);
            it = pending_launches.erase(it);
            removed_pending = true;
          } else {
            ++it;
          }
        }
      }
      for (const auto &pending : removed_pending_sessions) release_pending_runtime_holds(pending);
      {
        auto lg = _session_state.lock();
        for (auto it = _session_state->sessions.begin(); it != _session_state->sessions.end();) {
          const auto &session = *it;
          const bool all_clients = client_uuid.empty();
          if ((all_clients || stream::session::uuid_match(*session, client_uuid)) &&
              stream::session::remote_role_match(*session, role, generation)) {
            to_cleanup.emplace_back(session);
            _session_state->client_uuids.erase(session.get());
            _session_state->vulkan_hdr_layer_sessions.erase(session.get());
            it = _session_state->sessions.erase(it);
          } else {
            ++it;
          }
        }
        vulkan_hdr_layer_active = vulkan_hdr_layer_active_locked();
      }
#ifdef _WIN32
      set_vulkan_hdr_layer_streaming_active(vulkan_hdr_layer_active);
#endif
      for (auto &session : to_cleanup) {
        stream::session::stop(*session);
        stream::session::join(*session, lifecycle_lock_held);
      }
      if (removed_pending) {
        std::unique_lock<std::mutex> lifecycle_lock {nvhttp::stream_lifecycle_mutex(), std::defer_lock};
        if (!lifecycle_lock_held) {
          lifecycle_lock.lock();
        }
        const stream::session::shared_runtime_finalize_context_t finalize_context {
          .virtual_display_guid_bytes = removed_pending_virtual_display_guid_bytes,
        };
        (void) stream::session::finalize_shared_runtime_if_idle(
          "rtsp_remote_role_pending_disconnect",
          finalize_context
        );
      }
      return removed_pending || !to_cleanup.empty();
    }

    void stop_startup_pool() {
      stopping.store(true, std::memory_order_release);
      startup_pool.stop();
      startup_pool.join();
    }

    std::shared_ptr<stream::session_t>
      find_session(const std::string_view &uuid) {
      auto lg = _session_state.lock();

      for (auto &session : _session_state->sessions) {
        if (stream::session::uuid_match(*session, uuid)) {
          return session;
        }
      }

      return nullptr;
    }

    std::list<std::string>
      get_all_session_uuids() {
      std::list<std::string> uuids;
      auto lg = _session_state.lock();
      for (auto &session : _session_state->sessions) {
        uuids.push_back(stream::session::uuid(*session));
      }
      return uuids;
    }

    std::vector<std::shared_ptr<stream::session_t>>
      get_sessions_snapshot() {
      std::vector<std::shared_ptr<stream::session_t>> sessions;
      auto lg = _session_state.lock();
      sessions.reserve(_session_state->sessions.size());
      for (auto &session : _session_state->sessions) {
        sessions.push_back(session);
      }
      return sessions;
    }

  private:
    struct session_state_t {
      std::set<std::shared_ptr<stream::session_t>> sessions;
      std::unordered_map<const stream::session_t *, std::string> client_uuids;
      std::unordered_set<const stream::session_t *> vulkan_hdr_layer_sessions;
      bool vulkan_hdr_layer_pending_stream = false;
    };

    sync_util::sync_t<session_state_t> _session_state;

    std::mutex pending_launches_mutex;
    std::unordered_map<std::uint32_t, pending_launch_t> pending_launches;
    std::string plaintext_route_warning;
    thread_pool_util::ThreadPool startup_pool;
    host_stream_control::startup_dispatch_t startup_tasks;
    std::atomic_bool stopping {false};
    std::optional<std::array<std::uint8_t, 16>> abandoned_startup_virtual_display_guid_bytes;
  };

  rtsp_server_t server {};

  bool launch_session_raise(std::shared_ptr<launch_session_t> launch_session) {
    return server.session_raise(std::move(launch_session));
  }

  std::string plaintext_route_warning() { return server.plaintext_warning(); }

  bool disconnect_game_sessions(const bool lifecycle_lock_held) {
    return server.disconnect_remote_role({}, remote_session::role_e::game, std::nullopt, lifecycle_lock_held);
  }

  bool disconnect_remote_role_session(const std::string_view client_uuid, const remote_session::role_e role, const std::uint64_t generation, const bool lifecycle_lock_held) {
    return server.disconnect_remote_role(client_uuid, role, generation, lifecycle_lock_held);
  }

  void launch_session_clear(uint32_t launch_session_id) {
    server.session_clear(launch_session_id);
  }

  bool has_pending_launch_or_startup(bool expire_pending) {
    return server.has_pending_launch_or_startup(expire_pending);
  }

  void set_vulkan_hdr_layer_pending_stream(bool active) {
    server.set_pending_vulkan_hdr_layer_stream(active);
  }

  int session_count() {
    // Ensure session_count is up-to-date
    server.clear(false);

    return server.session_count();
  }

  int session_count_no_cleanup() {
    return server.session_count();
  }

  std::shared_ptr<stream::session_t> find_session(const std::string_view &uuid) {
    return server.find_session(uuid);
  }

  std::list<std::string> get_all_session_uuids() {
    return server.get_all_session_uuids();
  }

  std::vector<std::shared_ptr<stream::session_t>> get_sessions_snapshot() {
    return server.get_sessions_snapshot();
  }

  void terminate_sessions(bool preserve_pending_launch) {
    server.clear(true, preserve_pending_launch);
  }

  bool has_running_video_for_client(std::string_view client_uuid) {
    return server.has_running_video_for_client(client_uuid);
  }

  std::list<std::string> get_all_session_client_uuids() {
    server.clear(false);
    return server.get_all_client_uuids();
  }

  bool disconnect_client_sessions(const std::string &client_uuid) {
    return disconnect_client_sessions_with_result(client_uuid).disconnected;
  }

  client_disconnect_result_t disconnect_client_sessions_with_result(const std::string &client_uuid, const bool graceful) {
    server.clear(false);
    return server.disconnect_client(client_uuid, graceful);
  }

  void route_launch(void *, const rust_str_t address, void *candidates, void (*add)(void *candidates, const rust_rtsp_launch_t *launch)) {
    const auto routed = server.route_candidates({address.data, address.length});
    auto add_launch = [&](const std::shared_ptr<launch_session_t> &session) {
      if (session->rtsp_encrypted && session->gcm_key.size() != 16) return;
      const rust_rtsp_launch_t launch {
        .handle = new std::shared_ptr<launch_session_t>(session),
        .key = session->rtsp_encrypted ? session->gcm_key.data() : nullptr,
        .ping_payload = {session->av_ping_payload.data(), session->av_ping_payload.size()},
        .connect_data = session->control_connect_data,
      };
      add(candidates, &launch);
    };
    if (routed.plaintext) add_launch(routed.plaintext);
    for (const auto &session : routed.encrypted) add_launch(session);
  }

  void release_launch(void *, void *launch) {
    delete static_cast<std::shared_ptr<launch_session_t> *>(launch);
  }

  rust_rtsp_description_t describe_launch(void *, void *launch, const rust_str_t address) {
    auto &session = **static_cast<std::shared_ptr<launch_session_t> *>(launch);
    // ANNOUNCE must explicitly accept this exact offer before the encoder is selected.
    session.audio_codec_offered.clear();
    if (config::audio.format == "ac3"sv && audio::ac3_available()) {
      session.audio_codec_offered = "AC3";
    } else if (config::audio.format == "eac3"sv && audio::eac3_available()) {
      session.audio_codec_offered = "EAC3";
    }
    rust_rtsp_description_t description {
      .audio_codec_offer = {session.audio_codec_offered.data(), session.audio_codec_offered.size()},
      .feature_flags = static_cast<std::uint32_t>(platf::get_capabilities() | platf::platform_caps::client_key_repeat),
      .encryption_mode = net::encryption_mode_for_address(boost::asio::ip::make_address(std::string {address.data, address.length})),
      .ref_frame_invalidation = video::last_encoder_probe_supported_ref_frames_invalidation,
      .hevc_mode = video::active_hevc_mode,
      .av1_mode = video::active_av1_mode,
      .pyrowave_mode = video::active_pyrowave_mode,
      .surround_params = {session.surround_params.data(), session.surround_params.size()},
    };
    static_assert(std::extent_v<decltype(description.audio_configs)> == audio::MAX_STREAM_CONFIG);
    for (int x = 0; x < audio::MAX_STREAM_CONFIG; ++x) {
      const auto &config = audio::stream_configs[x];
      description.audio_configs[x] = {config.channelCount, config.streams, config.coupledStreams, config.mapping};
    }
    return description;
  }

  void announce_launch(void *, void *launch, const rust_rtsp_announce_t *request, const rust_str_t remote, const rust_str_t local, rust_rtsp_reply_t *raw_reply) {
    // Capture before anything else: cancellation may clear this launch before worker submission.
    const auto intake_ticket = host_stream_control::request_ticket();
    std::shared_ptr<rust_rtsp_reply_t> reply {raw_reply, rust_rtsp_reply_free};
    const auto session = *static_cast<std::shared_ptr<launch_session_t> *>(launch);

    stream::config_t config {};
    config.gen1_framegen_fix = false;
    config.gen2_framegen_fix = false;
    config.frame_generation_enabled = false;
    config.audio.flags[audio::config_t::HOST_AUDIO] = session->host_audio;
    config.audio.channels = request->audio_channels;
    config.audio.mask = request->audio_mask;
    config.audio.packetDuration = request->audio_packet_duration;
    config.audio.flags[audio::config_t::HIGH_QUALITY] = request->audio_high_quality;
    config.controlProtocolType = request->control_protocol_type;
    config.packetsize = request->packet_size;
    config.minRequiredFecPackets = request->min_required_fec_packets;
    config.mlFeatureFlags = request->ml_feature_flags;
    config.audioQosType = request->audio_qos_type;
    config.videoQosType = request->video_qos_type;
    config.encryptionFlagsEnabled = request->encryption_flags_enabled;
    config.monitor.height = request->height;
    config.monitor.width = request->width;
    config.monitor.framerate = request->framerate;
    config.monitor.encodingFramerate = request->encoding_framerate;
    config.monitor.framerateX100 = request->framerate_x100;
    config.monitor.bitrate = request->bitrate;
    config.monitor.client_requested_bitrate = config.monitor.bitrate;
    config.monitor.slicesPerFrame = request->slices_per_frame;
    config.monitor.numRefFrames = request->num_ref_frames;
    config.monitor.encoderCscMode = request->encoder_csc_mode;
    config.monitor.videoFormat = request->video_format;
    config.monitor.dynamicRange = request->dynamic_range;
    config.monitor.chromaSamplingType = request->chroma_sampling_type;
    config.monitor.enableIntraRefresh = request->enable_intra_refresh;
    config.monitor.vrr_low_latency = session->client_vrr_requested;
    std::int64_t configuredBitrateKbps = request->configured_bitrate_kbps;

    if (config.audio.channels != 2 && session->surround_params.length() > 3) {
      // Channels
      std::uint8_t c = session->surround_params[0] - '0';
      // Streams
      std::uint8_t n = session->surround_params[1] - '0';
      // Coupled streams
      std::uint8_t m = session->surround_params[2] - '0';
      auto valid = false;
      if ((c == 6 || c == 8) && c == config.audio.channels && n + m == c && session->surround_params.length() == c + 3) {
        config.audio.customStreamParams.channelCount = c;
        config.audio.customStreamParams.streams = n;
        config.audio.customStreamParams.coupledStreams = m;
        valid = true;
        for (std::uint8_t i = 0; i < c; i++) {
          config.audio.customStreamParams.mapping[i] = session->surround_params[i + 3] - '0';
          if (config.audio.customStreamParams.mapping[i] >= c) {
            valid = false;
            break;
          }
        }
      }
      config.audio.flags[audio::config_t::CUSTOM_SURROUND_PARAMS] = valid;
    }
    // Select Dolby only when ANNOUNCE accepts the exact codec offered in DESCRIBE.
    const std::string_view accepted_audio_codec {request->audio_codec_accept.data, request->audio_codec_accept.length};
    const bool client_accepted_audio_codec =
      !session->audio_codec_offered.empty() && accepted_audio_codec == session->audio_codec_offered;
    const bool ac3_encoder_available = session->audio_codec_offered == "AC3"sv && audio::ac3_available();
    const bool eac3_encoder_available = session->audio_codec_offered == "EAC3"sv && audio::eac3_available();
    const bool selected_encoder_available = ac3_encoder_available || eac3_encoder_available;
    const bool supported_dolby_channel_count = config.audio.channels == 2 || config.audio.channels == 6;

    // Once a client has explicitly accepted an advertised codec, do not silently
    // change the negotiated codec if its encoder or requested channel layout is unsupported.
    if (client_accepted_audio_codec && (!selected_encoder_available || !supported_dolby_channel_count)) {
      BOOST_LOG(error) << "Client accepted a Dolby codec that cannot be provided for the requested stream";
      rust_rtsp_reply(reply.get(), 400, nullptr);
      return;
    }
    const auto selected_audio_codec = audio::configure_dolby_audio(
      config.audio,
      session->audio_codec_offered,
      accepted_audio_codec,
      ac3_encoder_available,
      eac3_encoder_available,
      config::audio.high_quality_audio
    );
    if (config::audio.format != "opus"sv && session->audio_codec_offered.empty()) {
      BOOST_LOG(warning) << "Dolby audio format ["sv << config::audio.format
                         << "] was selected, but its FFmpeg encoder is unavailable; using Opus"sv;
    } else if (!session->audio_codec_offered.empty() && !client_accepted_audio_codec) {
      BOOST_LOG(info) << "Client did not accept "sv << session->audio_codec_offered << "; falling back to Opus"sv;
    }

    if (session->continuous_audio) {
      BOOST_LOG(info) << "Client requested continuous audio"sv;
      config.audio.flags[audio::config_t::CONTINUOUS_AUDIO] = true;
    }

    if (config.monitor.vrr_low_latency) {
      BOOST_LOG(info) << "Client requested VRR low-latency stream policy";
    }

    const bool pyrowave_session = config.monitor.videoFormat == pyrowave::protocol::BITSTREAM_FORMAT;
    if (pyrowave_session) {
      // Aurora's adaptive-FEC attribute or our record-framing feature bit selects
      // record framing; other PyroWave clients get length-prefixed frames.
      const auto pyrowave_features = request->pyrowave_has_features ? std::optional {request->pyrowave_features} : std::nullopt;
      config.monitor.pyrowave_framing = pyrowave::policy::select_framing(request->pyrowave_adaptive_fec, pyrowave_features);
      config.monitor.packetsize = config.packetsize;
      config.monitor.pyrowave_min_parity_shards = std::max(2, config.minRequiredFecPackets);
      config.monitor.pyrowave_peer_link_bps = request->pyrowave_peer_link_bps;
      config.monitor.pyrowave_peer_pace_bps = request->pyrowave_peer_pace_bps;
      BOOST_LOG(info) << "Client requested PyroWave: framing="sv
                      << (config.monitor.pyrowave_framing == pyrowave::policy::framing_e::records ? "records"sv : "length-prefixed"sv)
                      << ", features="sv << pyrowave_features.value_or(0)
                      << ", adaptiveFec="sv << (request->pyrowave_adaptive_fec ? "sent"sv : "absent"sv)
                      << ", packetSize="sv << config.packetsize;
    }

    const bool prefer_10bit_sdr = effective_10bit_sdr_requested(*session);
    const bool hevc_main10 = config.monitor.videoFormat == 1 && video::active_hevc_mode >= 3;
    const bool av1_main10 = config.monitor.videoFormat == 2 && video::active_av1_mode >= 3;
    const bool pyrowave_10bit = pyrowave_session && video::active_pyrowave_mode >= 2;
    const bool supports_10bit_dynamic_range = hevc_main10 || av1_main10 || pyrowave_10bit;
    config.monitor.force_sdr = session->force_sdr;
    if (prefer_10bit_sdr) {
      if (supports_10bit_dynamic_range) {
        BOOST_LOG(info) << "Client requested HDR, but 10-bit SDR is enabled for it; encoding Main10 without HDR";
        config.monitor.dynamicRange = 1;
        config.monitor.prefer_sdr_10bit = true;
      } else {
        config.monitor.dynamicRange = 0;
        config.monitor.prefer_sdr_10bit = false;
        BOOST_LOG(info) << "10-bit SDR is enabled for this client, but Main10 is unavailable; using 8-bit SDR encode";
      }
    } else if (config.monitor.dynamicRange == 0) {
      // A PyroWave bitstream does not carry its bit depth: the client sizes its planes
      // from the profile it negotiated, so never upgrade an 8-bit PyroWave request.
      if (session->enable_hdr && supports_10bit_dynamic_range && !pyrowave_session) {
        BOOST_LOG(info) << "RTSP ANNOUNCE requested SDR while launch HDR is enabled; using HDR 10-bit encode";
        config.monitor.dynamicRange = 1;
      }
    }
    apply_rtx_hdr_stream_policy(config.monitor);

    const auto remote_address = boost::asio::ip::make_address(std::string {remote.data, remote.length});
#if defined(_WIN32) || defined(__linux__)
    if (pyrowave_session) {
      const auto link_bps = pyrowave::bandwidth::pacing_link_bps(
        platf::routed_link_bps(boost::asio::ip::make_address(std::string {local.data, local.length}), remote_address), config.monitor.pyrowave_peer_link_bps);
      if (link_bps) {
        const auto limit_kbps = static_cast<std::int64_t>(link_bps / 1000);
        const auto requested = configuredBitrateKbps ? configuredBitrateKbps : config.monitor.bitrate;
        configuredBitrateKbps = std::min<std::int64_t>(requested, limit_kbps);
        if (configuredBitrateKbps < requested) {
          BOOST_LOG(warning) << "PyroWave bandwidth capped at " << configuredBitrateKbps
                             << " kbps for the routed wired link, including FEC and headers";
        }
      }
    }
#endif

    // If the client sent a configured bitrate, we will choose the actual bitrate ourselves
    // by using FEC percentage and audio quality settings. If the calculated bitrate ends up
    // too low, we'll allow it to exceed the limits rather than reducing the encoding bitrate
    // down to nearly nothing.
    if (configuredBitrateKbps) {
      BOOST_LOG(debug) << "Client configured bitrate is "sv << configuredBitrateKbps << " Kbps"sv;

      // Preserve the original wire-bandwidth budget the client asked for so the
      // UI can show it alongside the post-adjustment encoder bitrate.
      config.monitor.client_requested_bitrate = static_cast<int>(configuredBitrateKbps);

      // If the FEC percentage isn't too high, adjust the configured bitrate to ensure video
      // traffic doesn't exceed the user's selected bitrate when the FEC shards are included.
      // PyroWave only adds parity to its few critical packets (see stream.cpp), so it
      // reserves its baseline parity and packet overhead in the per-frame budget.
      if (config::stream.fec_percentage <= 80 && !pyrowave_session) {
        configuredBitrateKbps /= 100.f / (100 - config::stream.fec_percentage);
      }

      // Account for the selected audio codec's bitrate without changing the Opus calculation.
      int audioBitrateAdjustment {};
      if (config.audio.use_ac3 || config.audio.use_eac3) {
        audioBitrateAdjustment = audio::dolby_bitrate_kbps(
          config.audio.use_eac3,
          config.audio.high_quality_dolby,
          config.audio.channels
        );
      } else {
        audioBitrateAdjustment = (config.audio.flags[audio::config_t::HIGH_QUALITY] ? 256 : 96) * config.audio.channels;
      }
      // Audio adds two parity packets for every four data packets. Include
      // that fixed 50% FEC cost inside PyroWave's total wire budget too.
      if (pyrowave_session) audioBitrateAdjustment = (audioBitrateAdjustment * 3 + 1) / 2;
      configuredBitrateKbps -= pyrowave_session ? audioBitrateAdjustment :
                                                   std::min((std::int64_t) audioBitrateAdjustment, configuredBitrateKbps / 5);

      // Reduce it by another 500Kbps to account for A/V packet overhead and control data
      // traffic (capped at 10% reduction).
      configuredBitrateKbps -= pyrowave_session ? 500 : std::min((std::int64_t) 500, configuredBitrateKbps / 10);
      if (pyrowave_session && configuredBitrateKbps <= 0) {
        BOOST_LOG(warning) << "PyroWave bandwidth budget cannot accommodate audio and control overhead";
        rust_rtsp_reply(reply.get(), 400, nullptr);
        return;
      }

      BOOST_LOG(debug) << "Final adjusted video encoding bitrate is "sv << configuredBitrateKbps << " Kbps"sv;
      config.monitor.bitrate = (int) configuredBitrateKbps;
    }

    if (config.monitor.videoFormat == 1 && video::active_hevc_mode == 1) {
      BOOST_LOG(warning) << "HEVC is disabled, yet the client requested HEVC"sv;
      rust_rtsp_reply(reply.get(), 400, nullptr);
      return;
    }

    if (config.monitor.videoFormat == 2 && video::active_av1_mode == 1) {
      BOOST_LOG(warning) << "AV1 is disabled, yet the client requested AV1"sv;
      rust_rtsp_reply(reply.get(), 400, nullptr);
      return;
    }

    if (pyrowave_session && video::active_pyrowave_mode < 2) {
      BOOST_LOG(warning) << "PyroWave is disabled or unsupported, yet the client requested PyroWave"sv;
      rust_rtsp_reply(reply.get(), 400, nullptr);
      return;
    }

    // Check that any required encryption is enabled
    if (net::encryption_mode_for_address(remote_address) == config::ENCRYPTION_MODE_MANDATORY &&
        (config.encryptionFlagsEnabled & (SS_ENC_VIDEO | SS_ENC_AUDIO)) != (SS_ENC_VIDEO | SS_ENC_AUDIO)) {
      BOOST_LOG(error) << "Rejecting client that cannot comply with mandatory encryption requirement"sv;
      rust_rtsp_reply(reply.get(), 403, nullptr);
      return;
    }

    const std::string client_uuid = session->client_uuid;
    auto launch_session = make_startup_launch_session_snapshot(*session);
    try {
      server.run_startup([reply, launch_session, config = std::move(config), remote_address = remote_address.to_string(), client_uuid, selected_audio_codec](bool admitted) mutable {
        // Apply deferred updates and take the hot-apply gate on the startup worker so
        // display/config churn cannot stall the RTSP listener.
        std::unique_lock<std::mutex> lifecycle_lock(nvhttp::stream_lifecycle_mutex());
        const auto pending_launch = admitted ? server.pending_launch(launch_session->id) : nullptr;
        if (!admitted || !pending_launch ||
            pending_launch->id != launch_session->id ||
            pending_launch->unique_id != launch_session->unique_id ||
            !server.retain_pending_runtime_holds(launch_session)) {
          // The launch may have timed out or been canceled while this worker
          // waited for lifecycle ownership. Never resurrect that stale request.
          BOOST_LOG(info) << "Discarding canceled or expired RTSP startup request.";
          rust_rtsp_reply(reply.get(), 503, nullptr);
          return;
        }

        auto release_startup_holds = util::fail_guard([&] {
          launch_session->audio_context_guard.reset();
          launch_session->display_power_guard.reset();
          launch_session->exact_target_hold.reset();
        });
        config::maybe_apply_deferred();
        auto _hot_apply_gate = config::acquire_apply_read_gate();

        config.gen1_framegen_fix = launch_session->gen1_framegen_fix;
        config.gen2_framegen_fix = launch_session->gen2_framegen_fix;
        config.frame_generation_enabled = launch_session->frame_generation_enabled;
        config.lossless_scaling_framegen = launch_session->lossless_scaling_framegen;
        config.frame_generation_provider = launch_session->frame_generation_provider;
        config.lossless_scaling_target_fps = launch_session->lossless_scaling_target_fps;
        config.lossless_scaling_rtss_limit = launch_session->lossless_scaling_rtss_limit;

        std::shared_ptr<stream::session_t> stream_session;
        bool startup_failed = true;
        bool failed_before_control_registration = false;
        std::string startup_error;

        try {
          stream_session = stream::session::alloc(config, *launch_session);
          const int start_result = stream::session::start(*stream_session, remote_address);
          startup_failed = start_result != 0;
          // The explicit -1 return is before control registration. Exceptions
          // may occur later and must not retire a potentially started session.
          failed_before_control_registration = start_result == -1;
        } catch (const std::exception &e) {
          startup_error = e.what();
        } catch (...) {
          startup_error = "unknown exception";
        }

        const bool stream_hdr_enabled = activates_vulkan_hdr_layer_for_stream(config.monitor);
        if (!startup_failed) {
          // Publish the active session before releasing the lifecycle gate.
          // Cancellation can then find and synchronously join every started
          // session instead of racing the RTSP response.
          server.insert(stream_session, client_uuid, stream_session && stream_hdr_enabled);
          if (pending_launch->role == remote_session::role_e::monitor) pending_launch->monitor_stream_published = true;
        }
        if (failed_before_control_registration) server.retire_failed_monitor_start_locked(launch_session);
        if (startup_failed) {
          server.set_pending_vulkan_hdr_layer_stream(false);
          if (startup_error.empty()) {
            BOOST_LOG(error) << "Failed to start a streaming session"sv;
          } else {
            BOOST_LOG(error) << "Failed to start a streaming session: "sv << startup_error;
          }
          rust_rtsp_reply(reply.get(), 500, nullptr);
        } else {
          rust_rtsp_reply(reply.get(), 200, std::string(audio::dolby_codec_name(selected_audio_codec)).c_str());
        }
      }, intake_ticket);
    } catch (const std::exception &e) {
      BOOST_LOG(error) << "Failed to queue RTSP ANNOUNCE startup task: "sv << e.what();
      rust_rtsp_reply(reply.get(), 500, nullptr);
    } catch (...) {
      BOOST_LOG(error) << "Failed to queue RTSP ANNOUNCE startup task with an unknown exception"sv;
      rust_rtsp_reply(reply.get(), 500, nullptr);
    }
  }

  void start() {
    platf::set_thread_name("rtsp");
    auto shutdown_event = mail::man->event<bool>(mail::shutdown);
    auto broadcast_shutdown_event = mail::man->event<bool>(mail::broadcast_shutdown);

    const auto port = net::map_port(RTSP_SETUP_PORT);
    rust_service_t service {rust_rtsp_serve(
      net::get_bind_address(net::af_from_enum_string(config::sunshine.address_family)).c_str(),
      port,
      net::map_port(stream::VIDEO_STREAM_PORT),
      net::map_port(stream::AUDIO_STREAM_PORT),
      net::map_port(stream::CONTROL_PORT),
      {
        .context = nullptr,
        .route = route_launch,
        .release = release_launch,
        .describe = describe_launch,
        .announce = announce_launch,
      }
    )};
    if (!service) {
      BOOST_LOG(fatal) << "Couldn't bind RTSP server to port ["sv << port << ']';
      shutdown_event->raise(true);
      return;
    }
    server.start_startup_pool();

    while (!shutdown_event->peek()) {
      std::this_thread::sleep_for(500ms);
      server.expire_pending();
      server.clear(broadcast_shutdown_event->peek());
    }

    // Drain startup workers while the listener still runs so their ANNOUNCE responses get sent.
    server.stop_startup_pool();
    service.reset();
    server.clear();
  }
}  // namespace rtsp_stream
