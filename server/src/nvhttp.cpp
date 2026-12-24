/**
 * @file src/nvhttp.cpp
 * @brief Definitions for the nvhttp (GameStream) server.
 */
// macros
#define BOOST_BIND_GLOBAL_PLACEHOLDERS

// standard includes
#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <format>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <ranges>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

// lib includes
#include <boost/algorithm/string/predicate.hpp>

// local includes
#include "rust.h"
#include "host_stream_control.h"
#include "display_device.h"
#include "display_helper_integration.h"
#include "globals.h"
#include "rust_stats.h"
#include "logging.h"
#include "nvhttp.h"
#include "power_action.h"
#include "platform/common.h"
#include "managed_app_focus.h"
#include "rust_games.h"
#ifdef _WIN32
  #include "platform/windows/display.h"
  #include "platform/windows/misc.h"
  #include "platform/windows/virtual_display.h"
#elif defined(__linux__)
  #include "platform/linux/display.h"
  #include "platform/linux/routed_link.h"
#endif

#include "rtsp.h"
#include "rust_desk.h"
#include "rust_web.h"
#include "stream.h"
#include "utility.h"
#include "video.h"

using namespace std::literals;

namespace nvhttp {

  namespace {
    bool has_stream_session_activity(bool expire_pending = true) {
      // RTSP removes STOPPING sessions from session_count() before stream::session::join()
      // returns; pending launches/creations reserve the process-wide runtime layer
      // before either protocol publishes an active session.
      return rtsp_stream::has_pending_launch_or_startup(expire_pending) ||
             rtsp_stream::session_count_no_cleanup() > 0 ||
             stream::session::running_sessions.load(std::memory_order_acquire) != 0 ||
             stream::session::teardown_sessions.load(std::memory_order_acquire) != 0;
    }
  }  // namespace

#ifdef _WIN32
  namespace {
    void log_http_encoder_capabilities(
      const video::advertised_encoder_capabilities_t &caps,
      bool probe_complete,
      std::string_view adapter_identity,
      std::string_view reason
    ) {
      if (!rust_log_is_enabled(debug.severity)) {
        return;
      }
      const auto message = std::format(
        "HTTP encoder capabilities: adapter='{}', probe_complete={}, hdr={}, hevc_mode={}, av1_mode={}, pyrowave_mode={}, yuv444=[{},{},{}], source={}.",
        adapter_identity,
        probe_complete,
        caps.hevc_mode == 3 || caps.av1_mode == 3,
        caps.hevc_mode,
        caps.av1_mode,
        caps.pyrowave_mode,
        caps.yuv444_for_codec[0],
        caps.yuv444_for_codec[1],
        caps.yuv444_for_codec[2],
        reason
      );
      // Discovery and web UI polling share this snapshot. Serialize comparison
      // and emission so concurrent identical responses produce one Debug line.
      static std::mutex mutex;
      static std::string last_message;
      std::lock_guard lock {mutex};
      auto &logger = message == last_message ? verbose : debug;
      BOOST_LOG(logger) << message;
      last_message = message;
    }

    bool has_active_or_stopping_stream_session();

    video::advertised_encoder_capabilities_t advertised_encoder_capabilities_for_http() {
      std::optional<video::encoder_probe_adapter_hint_lease_t> idle_virtual_adapter_hint;
      std::optional<LUID> idle_virtual_required_adapter;
      if (config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled &&
          !has_stream_session_activity()) {
        const auto intended_adapter = platf::resolve_preferred_render_adapter(
          config::video.adapter_name,
          config::video.adapter_pnp_id
        );
        if (intended_adapter) {
          idle_virtual_required_adapter = *intended_adapter.luid;
          idle_virtual_adapter_hint =
            video::set_pending_virtual_display_adapter_hint(*intended_adapter.luid);
        }
      }
      auto idle_virtual_adapter_hint_guard = util::fail_guard([&] {
        if (idle_virtual_adapter_hint) {
          (void) video::clear_pending_virtual_display_adapter_hint(*idle_virtual_adapter_hint);
        }
      });

      std::string adapter_identity;
      const auto publish = [&adapter_identity](
                             video::advertised_encoder_capabilities_t caps,
                             const bool probe_complete,
                             const std::string_view reason
                           ) {
        log_http_encoder_capabilities(caps, probe_complete, adapter_identity, reason);
        return caps;
      };

      bool probe_complete = false;
      auto caps = video::advertised_encoder_capabilities(false, &probe_complete, &adapter_identity);
      if (probe_complete) {
        return publish(std::move(caps), true, "matching-cache");
      }

      // Session starts publish their pending owner while holding this gate.
      // Hold it through the idle decision and temporary-display probe so a
      // new start cannot enter between the counter samples below.
      std::unique_lock<std::mutex> lifecycle_lock(
        stream_lifecycle_mutex(),
        std::try_to_lock
      );
      if (!lifecycle_lock.owns_lock()) {
        return publish(std::move(caps), false, "lifecycle-gate");
      }
      caps = video::advertised_encoder_capabilities(false, &probe_complete, &adapter_identity);
      if (probe_complete) {
        return publish(std::move(caps), true, "matching-cache-after-gate");
      }

      if (has_active_or_stopping_stream_session()) {
        return publish(std::move(caps), false, "active-or-stopping-session");
      }

      auto ensure_result = VDISPLAY::ensure_display(idle_virtual_required_adapter);
      auto cleanup_probe_display = util::fail_guard([&ensure_result]() {
        VDISPLAY::cleanup_ensure_display(ensure_result);
      });
      if (idle_virtual_required_adapter && !ensure_result.owns_temporary_probe_request()) {
        BOOST_LOG(warning)
          << "HTTP capability discovery could not acquire a temporary-display lease; continuing with exact-adapter synthetic validation.";
      } else if (ensure_result.owns_temporary_probe_request() && !ensure_result.ready_for_capture()) {
        BOOST_LOG(info)
          << "HTTP capability discovery is probing synthetic surfaces before the temporary display is published.";
      }
      caps = video::advertised_encoder_capabilities(true, &probe_complete, &adapter_identity);
      return publish(std::move(caps), probe_complete, "idle-probe");
    }

    bool has_active_or_stopping_stream_session() {
      // Sample the generic/VDD cleanup signals on both sides of the protocol
      // activity snapshot. This closes both counter handoffs:
      //   launch: generic reservation -> pending protocol owner
      //   teardown: protocol owner -> generic cleanup reservation
      // Each writer publishes the successor before releasing the predecessor.
      if (rust_display_is_cleanup_in_progress() ||
          stream::session::cleanup_reservations.load(std::memory_order_acquire) != 0) {
        return true;
      }
      if (has_stream_session_activity()) {
        return true;
      }
      return rust_display_is_cleanup_in_progress() ||
             stream::session::cleanup_reservations.load(std::memory_order_acquire) != 0;
    }
  }  // namespace
#endif

  std::mutex &stream_lifecycle_mutex() {
    static std::mutex gate;
    return gate;
  }

#ifdef _WIN32
  void terminate_all_streams_from_host(const std::function<bool()> &authorized) {
    const bool drained = host_stream_control::terminate(authorized, [&] {
      rust_nvhttp_run_exclusive(const_cast<std::function<bool()> *>(&authorized), [](void *context) {
        if (!(*static_cast<const std::function<bool()> *>(context))()) return;
        stream::session::cleanup_reservation_t cleanup_reservation;
        BOOST_LOG(info) << "Host end-stream shortcut: ending all streams and restoring the physical desktop.";
        // Existing natural reapers/closes/expiry notifications have drained.
        // Joins acquire lifecycle themselves; admission is closed without holding
        // lifecycle, so terminal-owned nested cleanup cannot deadlock on it.
        rtsp_stream::terminate_sessions(false);
        rust_process_terminate_app(false);
        rust_monitor_shutdown();
        {
          // Old queued RTSP workers no longer own this epoch. Complete ordinary
          // runtime cleanup/config restoration before the final physical restore.
          std::unique_lock lifecycle_lock {stream_lifecycle_mutex()};
          (void) stream::session::finalize_shared_runtime_if_idle("host_end_stream", {.force_display_revert_when_idle = true});
          // A false finalizer result can mean either no armed work or retained
          // ownership after topology failure. Only the former is safe to finish.
          if (stream::session::has_shared_runtime_owner() ||
              !rust_topology_is_shutdown_complete()) {
            BOOST_LOG(error) << "Host end-stream shortcut: runtime/display ownership remains; physical recovery deferred. Retry after the teardown or topology failure is resolved.";
            return;
          }
        }
        const auto cleanup = rust_display_terminate_all("end_stream_hotkey");
        if (!cleanup.virtual_displays_removed || !cleanup.physical_display_recovered) {
          BOOST_LOG(warning) << "Host end-stream shortcut: display recovery did not confirm an active physical monitor.";
        }
      });
    });
    if (!drained) {
      BOOST_LOG(warning) << "Host end-stream shortcut: authorization changed or in-process activity did not drain within 30 seconds; physical recovery was not attempted.";
    }
  }
#endif

  namespace {
    constexpr std::size_t clipboard_formats_max_bytes = 32U * 1024U * 1024U;

    std::string_view to_view(rust_str_t text) {
      return {text.data, text.length};
    }

    std::shared_ptr<void> to_hold(rust_launch_hold_t *hold) {
      return hold ? std::shared_ptr<void>(hold, [](void *hold) {
        rust_launch_hold_free(static_cast<rust_launch_hold_t *>(hold));
      }) : nullptr;
    }

    std::shared_ptr<rtsp_stream::launch_session_t> to_launch_session(const rust_launch_session_t &raw) {
      const auto optional = [](int value) {
        return value > 0 ? std::optional {value} : std::nullopt;
      };
      auto session = std::make_shared<rtsp_stream::launch_session_t>();
      session->id = raw.id;
      session->role = static_cast<remote_session::role_e>(raw.role);
      session->role_generation = raw.role_generation;
      session->monitor_profile_uuid = to_view(raw.monitor_profile_uuid);
      if (raw.remote_capture_output.data) session->remote_capture_output = std::string {to_view(raw.remote_capture_output)};
      session->rtsp_source_address = to_view(raw.rtsp_source_address);
      session->gcm_key.assign(raw.gcm_key.data, raw.gcm_key.data + raw.gcm_key.length);
      session->iv.assign(std::begin(raw.iv), std::end(raw.iv));
      session->av_ping_payload = to_view(raw.av_ping_payload);
      session->control_connect_data = raw.control_connect_data;
      session->host_audio = raw.host_audio;
      session->unique_id = to_view(raw.unique_id);
      session->client_uuid = to_view(raw.client_uuid);
      session->client_name = to_view(raw.client_name);
      session->device_name = to_view(raw.device_name);
      session->width = raw.width;
      session->height = raw.height;
      session->fps = raw.fps;
      session->gcmap = raw.gcmap;
      session->gcpersist = raw.gcpersist;
      session->guide_button = {raw.guide_button_key, raw.guide_button_controller};
      session->playstation_gamepad_mask = raw.playstation_gamepad_mask;
      session->surround_info = raw.surround_info;
      session->surround_params = to_view(raw.surround_params);
      session->continuous_audio = raw.continuous_audio;
      session->enable_hdr = raw.enable_hdr;
      session->prefer_sdr_10bit = raw.prefer_sdr_10bit;
      session->force_sdr = raw.force_sdr;
      session->enable_sops = raw.enable_sops;
      session->client_vrr_requested = raw.client_vrr_requested;
      session->hide_cursor = raw.hide_cursor;
      session->efficient_encoding = raw.efficient_encoding;
      session->quiet_idle = raw.quiet_idle;
      session->desk_display = to_view(raw.desk_display);
      session->desk_audio = raw.desk_audio;
      session->client_display_mode_override = raw.client_display_mode_override;
      session->client_display_refresh_millihz = raw.client_display_refresh_millihz;
      session->secondary_game_client = raw.secondary_game_client;
      session->virtual_display = raw.virtual_display;
      session->normal_vdd_identity_token = raw.normal_vdd_identity_token;
      session->normal_vdd_owner_uuid = to_view(raw.normal_vdd_owner_uuid);
      if (raw.override_width > 0) session->resolution_override = rtsp_stream::launch_session_t::resolution_override_t {raw.override_width, raw.override_height};
      session->display_config_preapplied = raw.display_config_preapplied;
      session->display_config_preapply_attempted = raw.display_config_preapply_attempted;
      std::ranges::copy(raw.virtual_display_guid_bytes, session->virtual_display_guid_bytes.begin());
      session->frame_generation_enabled = raw.frame_generation_enabled;
      session->lossless_scaling_framegen = raw.lossless_scaling_framegen;
      session->framegen_refresh_rate = optional(raw.framegen_refresh_rate);
      if (raw.framegen_refresh_millihz > 0) session->framegen_refresh_millihz = raw.framegen_refresh_millihz;
      session->framegen_refresh_multiplier = raw.framegen_refresh_multiplier;
      session->framegen_fixed_refresh = raw.framegen_fixed_refresh;
      session->frame_generation_provider = to_view(raw.frame_generation_provider);
      session->lossless_scaling_target_fps = optional(raw.lossless_scaling_target_fps);
      session->lossless_scaling_rtss_limit = optional(raw.lossless_scaling_rtss_limit);
      session->rtsp_encrypted = raw.rtsp_encrypted;
      return session;
    }

    void pass_list(const std::vector<std::string> &list, void *context, rust_write_bytes_t write) {
      for (const auto &item : list) {
        rust_pass_string(context, write, item);
      }
    }

    const rust_launch_platform_t launch_platform {
      .has_stream_activity = [](bool expire_pending) {
        return has_stream_session_activity(expire_pending);
      },
      .disconnect_game_sessions = [] {
        return rtsp_stream::disconnect_game_sessions(true);
      },
      .release_terminated_game_displays = stream::session::release_terminated_game_displays,
      .disconnect_role = [](rust_str_t client, std::uint8_t role, std::uint64_t generation) {
        return rtsp_stream::disconnect_remote_role_session(to_view(client), static_cast<remote_session::role_e>(role), generation, true);
      },
      .raise = [](const rust_launch_session_t *raw, rust_launch_hold_t *audio, rust_launch_hold_t *power) {
        auto session = to_launch_session(*raw);
        session->audio_context_guard = to_hold(audio);
        session->display_power_guard = to_hold(power);
        return rtsp_stream::launch_session_raise(std::move(session));
      },
      .arm_shared_runtime_cleanup = [](const std::uint8_t *guid) {
        std::array<std::uint8_t, 16> bytes;
        std::copy_n(guid, bytes.size(), bytes.begin());
        stream::session::arm_shared_runtime_cleanup(bytes);
      },
      .set_vulkan_hdr_pending = [](bool active) {
#ifdef _WIN32
        rtsp_stream::set_vulkan_hdr_layer_pending_stream(active);
#endif
      },
      .finalize_shared_runtime = [](rust_str_t reason, bool restore) {
        return stream::session::finalize_shared_runtime_if_idle(to_view(reason), {.force_display_revert_when_idle = restore});
      },
      .get_plaintext_warning = [](void *context, rust_write_bytes_t write) {
        rust_pass_string(context, write, rtsp_stream::plaintext_route_warning());
      },
      .get_capture_outputs = [](void *context, rust_write_bytes_t write) {
        pass_list(platf::display_names(), context, write);
      },
      .probe_encoders = [] {
        return video::probe_encoders() != 0;
      },
      .has_successful_encoder_probe = video::has_successful_encoder_probe,
#ifdef _WIN32
      .windows = {
        .is_virtual_display_ready = [] {
          return VDISPLAY::vDisplayDriverStatus.load(std::memory_order_acquire) == VDISPLAY::DRIVER_STATUS::OK;
        },
        .cancel_paused_display_cleanup = stream::cancel_paused_display_cleanup,
        .get_output_state = [](rust_str_t output) {
          return static_cast<std::uint8_t>(display_device::get_output_state(std::string {to_view(output)}));
        },
        .set_adapter_hint = []() -> std::uint64_t {
          const auto adapter = platf::resolve_preferred_render_adapter(config::video.adapter_name, config::video.adapter_pnp_id);
          if (adapter) return video::set_pending_virtual_display_adapter_hint(*adapter.luid);
          BOOST_LOG(warning) << "Cannot publish the pending virtual-display adapter identity before creation (status="
                             << platf::adapter_resolution_status_name(adapter.status) << ").";
          return 0;
        },
        .mark_adapter_hint_ready = [](std::uint64_t lease) {
          (void) video::mark_pending_virtual_display_adapter_hint_ready_for_verification(lease);
        },
        .clear_adapter_hint = [](std::uint64_t lease) {
          (void) video::clear_pending_virtual_display_adapter_hint(lease);
        },
        .ensure_driver = [] {
          if (VDISPLAY::vDisplayDriverStatus.load(std::memory_order_acquire) != VDISPLAY::DRIVER_STATUS::OK) {
            VDISPLAY::initVDisplayDriver();
          }
          return static_cast<int>(VDISPLAY::vDisplayDriverStatus.load(std::memory_order_acquire));
        },
        .does_render_adapter_match = [](const std::uint8_t *guid, rust_str_t context) {
          GUID display_guid;
          std::memcpy(&display_guid, guid, sizeof(display_guid));
          return VDISPLAY::configuredRenderAdapterMatchesVirtualDisplay(display_guid, to_view(context));
        },
        .should_auto_enable_virtual_display = VDISPLAY::should_auto_enable_virtual_display,
        .set_client_scale_percent = VDISPLAY::set_client_scale_percent,
        .request_capture_reinit = [] {
          if (mail::man) mail::man->event<int>(mail::switch_display)->raise(-1);
        },
        .get_capture_output_hdr_state = [](rust_str_t output) {
          const auto hdr = platf::dxgi::capture_output_hdr_state(std::string {to_view(output)});
          return hdr ? int {*hdr} : -1;
        },
      },
#endif
    };

#ifdef _WIN32
    const rust_desk_platform_t desk_platform {
      .get_video_clock = stream::video_clock_now,
      .resize_streams = [](rust_str_t client, int w, int h) {
        return stream::resize_desk_sessions({client.data, client.length}, w, h);
      },
      .sudovda_ready = VDISPLAY::sudovdaReady,
      .supports_any_resolution = VDISPLAY::supportsRequestedResolutionCatalog,
      .ensure_driver_ready = VDISPLAY::ensure_driver_is_ready,
      .create_display = [](bool sudovda, const char *id, const char *label, std::uint32_t width, std::uint32_t height, std::uint32_t fps, const GUID *guid, bool any_resolution, void *context, void (*take)(void *, const char *, const char *)) {
        std::optional<VDISPLAY::VirtualDisplayCreationResult> created;
        if (sudovda) {
          created = VDISPLAY::createSudovdaDisplay(id, label, width, height, fps, *guid);
        } else {
          VDISPLAY::setWatchdogFeedingEnabled(true);
          created = VDISPLAY::createVirtualDisplay(id, label, nullptr, width, height, fps, *guid, 0, false, 1, std::nullopt, true, true, any_resolution);
        }
        if (!created) return;
        const auto name = platf::to_utf8(created->display_name.value_or(L""));
        const auto path = platf::to_utf8(created->monitor_device_path.value_or(L""));
        take(context, created->display_name ? name.c_str() : nullptr, created->monitor_device_path ? path.c_str() : nullptr);
      },
      .remove_display = [](bool sudovda, const GUID *guid) {
        return sudovda ? VDISPLAY::removeSudovdaDisplay(*guid) : VDISPLAY::removeVirtualDisplay(*guid);
      },
    };
#endif

    const rust_nvhttp_platform_t rust_platform {
      .is_tearing_down = [] {
        return stream::session::teardown_sessions.load(std::memory_order_acquire) != 0;
      },
      .terminate_sessions = rtsp_stream::terminate_sessions,
      .disconnect_sessions = [](rust_str_t client, bool graceful, void *context, rust_write_bytes_t write) {
        const auto disconnect = rtsp_stream::disconnect_client_sessions_with_result(std::string {to_view(client)}, graceful);
        for (std::size_t i = 0; write && i < disconnect.pending_roles.size(); ++i) {
          if (disconnect.pending_roles[i] == remote_session::role_e::input) {
            write(context, reinterpret_cast<const std::uint8_t *>(&disconnect.pending_generations[i]), sizeof(std::uint64_t));
          }
        }
        return disconnect.disconnected;
      },
      .has_running_video = [](rust_str_t client) {
        return rtsp_stream::has_running_video_for_client(to_view(client));
      },
      .has_session = [](rust_str_t client) {
        const auto connected = rtsp_stream::get_all_session_client_uuids();
        return std::ranges::find(connected, std::string_view {client.data, client.length}) != connected.end();
      },
      .set_bitrate = [](rust_str_t client, int kbps) {
        return stream::set_bitrate_for_sessions({client.data, client.length}, kbps);
      },
      .sleep_supported = power_action::native_sleep_supported,
      .sleep = power_action::native_sleep,
      .get_clipboard = [](bool formats, void *context, rust_write_bytes_t write) {
        rust_pass_string(context, write, formats ? platf::get_clipboard_formats(clipboard_formats_max_bytes) : platf::get_clipboard());
      },
      .get_clipboard_sequence = platf::get_clipboard_sequence,
      .set_clipboard = [](bool formats, rust_str_t content) {
        return formats ? platf::set_clipboard_formats({content.data, content.length}) : platf::set_clipboard({content.data, content.length});
      },
      .get_encoder_caps = [](void *context, rust_write_bytes_t write) {
#ifdef _WIN32
        const auto caps = advertised_encoder_capabilities_for_http();
#else
        const auto caps = video::advertised_encoder_capabilities(true);
#endif
        const nlohmann::json json {
          {"hevc_mode", caps.hevc_mode},
          {"av1_mode", caps.av1_mode},
          {"pyrowave_mode", caps.pyrowave_mode},
          {"yuv444", caps.yuv444_for_codec},
        };
        rust_pass_string(context, write, json.dump());
      },
      .get_mac_address = [](rust_str_t local, void *context, rust_write_bytes_t write) {
        rust_pass_string(context, write, platf::get_mac_address(to_view(local)));
      },
      .get_link_bps = []([[maybe_unused]] rust_str_t local, [[maybe_unused]] rust_str_t remote) -> std::uint64_t {
#if defined(_WIN32) || defined(__linux__)
        return platf::routed_link_bps(boost::asio::ip::make_address(to_view(local)), boost::asio::ip::make_address(to_view(remote)));
#else
        return 0;
#endif
      },
    };
  }  // namespace

  void init_process() {
    static std::unique_ptr<managed_app_focus::session> focus;
    static constexpr auto to_string = [](rust_str_t value) {
      return std::string {value.data, value.length};
    };
    static constexpr auto to_paths = [](const rust_str_t *dirs, std::size_t count) {
      std::vector<std::filesystem::path> paths;
      for (std::size_t i = 0; i < count; ++i) paths.emplace_back(to_string(dirs[i]));
      return paths;
    };
    static const rust_process_platform_t platform {
      .start_focus = [](rust_str_t kind, rust_str_t id, const rust_str_t *dirs, std::size_t count) {
        focus = managed_app_focus::start({to_string(kind), to_string(id), to_paths(dirs, count)}, {config::app_focus.attempts, config::app_focus.timeout_secs, config::app_focus.exit_on_first});
      },
      .stop_focus = [] {
        focus.reset();
      },
      .shutdown_requested = [] {
        return mail::man && mail::man->event<bool>(mail::shutdown)->peek();
      },
      .reap_detached = [] {
#ifndef _WIN32
        boost_process_shim::child::reap_detached();
#endif
      },
      .get_start_ticket = host_stream_control::request_ticket,
      .enter_start = [](std::uint64_t ticket) -> void * {
        auto admission = std::make_unique<host_stream_control::start_guard_t>(ticket);
        return *admission ? admission.release() : nullptr;
      },
      .leave_start = [](void *admission) {
        delete static_cast<host_stream_control::start_guard_t *>(admission);
      },
      .enter_activity = []() -> void * {
        auto activity = std::make_unique<host_stream_control::activity_guard_t>();
        return *activity ? activity.release() : nullptr;
      },
      .leave_activity = [](void *activity) {
        delete static_cast<host_stream_control::activity_guard_t *>(activity);
      },
      .lock_lifecycle = [] {
        stream_lifecycle_mutex().lock();
      },
      .try_lock_lifecycle = [] {
        return stream_lifecycle_mutex().try_lock();
      },
      .unlock_lifecycle = [] {
        stream_lifecycle_mutex().unlock();
      },
      .has_capture_owner = [] {
        return stream::session::has_capture_runtime_owner();
      },
      .has_shared_owner = [] {
        return stream::session::has_shared_runtime_owner();
      },
      .reserve_cleanup = []() -> void * {
        return new stream::session::cleanup_reservation_t;
      },
      .release_cleanup = [](void *reservation) {
        delete static_cast<stream::session::cleanup_reservation_t *>(reservation);
      },
      .get_session_count = rtsp_stream::session_count_no_cleanup,
    };
    rust_process_init(&platform);
    rust_launch_init(&launch_platform);
  }

  void start() {
    platf::set_thread_name("nvhttp");
    auto shutdown_event = mail::man->event<bool>(mail::shutdown);

    // Do not expose a newly generated uniqueid when durable pairing state is
    // unavailable, but do not exit either: that put the host in a service
    // restart loop and took the Web UI down with it. Keep the rest of the
    // host up and retry until the filesystem or profile issue is repaired.
    std::chrono::seconds retry_delay = 15s;
    while (!rust_servers_load_state()) {
      BOOST_LOG(error) << "Pairing and streaming are unavailable because durable pairing state could not be loaded; retrying in "sv
                       << retry_delay.count() << " seconds."sv;
      if (shutdown_event->view(retry_delay)) {
        return;
      }
      retry_delay = std::min<std::chrono::seconds>(retry_delay * 2, 5min);
    }

#ifdef _WIN32
    rust_desk_init(&desk_platform);
#endif

    auto *servers = rust_nvhttp_start(&rust_platform);
    if (!servers) {
      shutdown_event->raise(true);
    }
#ifdef _WIN32
    rust_hotkeys_start_end_stream([](const void *context, bool (*is_authorized)(const void *context)) {
      terminate_all_streams_from_host([&] { return is_authorized(context); });
    });
    auto stop_hotkey = util::fail_guard([] { rust_hotkeys_stop_end_stream(); });
#endif

    // Wait for any event
    shutdown_event->view();

#ifdef __linux__
    rust_nvhttp_stop_admission();
    if (const char *machine_host = std::getenv("VIBESHINE_MACHINE_HOST"); machine_host && machine_host[0] == '1' && machine_host[1] == '\0') {
      // Publish the handoff fence before any session destructor can recompose,
      // restore, or disconnect a compositor-owned output.
      rust_linux_display_preserve_for_shutdown();
    }
#endif

#ifdef _WIN32
    rust_hotkeys_stop_end_stream();
    stop_hotkey.disable();
#endif
    if (servers) {
      rust_stop_service(servers);
    }
    rust_nvhttp_join();
    rust_hardware_metrics_stop();
    {
      std::unique_lock<std::mutex> lifecycle_lock(stream_lifecycle_mutex());
      (void) stream::session::finalize_shared_runtime_if_idle("shutdown", {.force_display_revert_when_idle = true});
    }
    rtsp_stream::terminate_sessions(false);
    rust_monitor_shutdown();
    rust_monitor_cleanup_idle();
  }
}  // namespace nvhttp
