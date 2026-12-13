/**
 * @file src/platform/linux/display.cpp
 * @brief Launch session marshaling and host callbacks for the Linux session displays in Rust.
 */
#include "display.h"
#include "display_restore_capture.h"

#include "src/config.h"
#include "src/display_device.h"
#include "src/nvhttp.h"
#include "src/process.h"
#include "src/rtsp.h"
#include "src/session_display_policy.h"
#include "src/state_storage.h"
#include "src/stream.h"

#ifdef SUNSHINE_BUILD_GAMESCOPE
  #include "gamescopegrab.h"
#endif

#include <nlohmann/json.hpp>

namespace platf::linux_display {
  namespace {
    using mutation_t = display_target::registry_t::mutation_t;

    void write_strings(const std::vector<std::string> &strings, void *context, rust_write_bytes_t write) {
      for (const auto &string : strings) {
        write(context, reinterpret_cast<const std::uint8_t *>(string.data()), string.size());
      }
    }

    void parse_request(void *context, rust_linux_display_session_t *raw) {
      const auto &session = *static_cast<rtsp_stream::launch_session_t *>(context);
      auto effective_video = config::video;
      effective_video.output_name = session.virtual_display_device_id;
      effective_video.dd.configuration_option = proc::display_policy::effective_preparation(config::video.dd.configuration_option, session);
      const auto parsed = display_device::parse_configuration(effective_video, session);
      raw->parse_failed = std::holds_alternative<display_device::failed_to_parse_tag_t>(parsed);
      const auto floating_point = [](const display_device::FloatingPoint &value) {
        if (const auto *number = std::get_if<double>(&value)) return *number;
        const auto &rational = std::get<display_device::Rational>(value);
        return rational.m_denominator == 0 ? 0.0 : static_cast<double>(rational.m_numerator) / rational.m_denominator;
      };
      if (const auto *request = std::get_if<display_device::SingleDisplayConfiguration>(&parsed)) {
        raw->has_resolution = request->m_resolution.has_value();
        if (request->m_resolution) {
          raw->resolution_width = request->m_resolution->m_width;
          raw->resolution_height = request->m_resolution->m_height;
        }
        raw->has_refresh = request->m_refresh_rate.has_value();
        if (request->m_refresh_rate) raw->refresh_hz = floating_point(*request->m_refresh_rate);
        raw->hdr_state = request->m_hdr_state ? *request->m_hdr_state == display_device::HdrState::Enabled : -1;
      } else {
        raw->has_resolution = true;
        raw->resolution_width = std::max(1, session.resolution_override ? session.resolution_override->width : session.width);
        raw->resolution_height = std::max(1, session.resolution_override ? session.resolution_override->height : session.height);
        raw->has_refresh = true;
        raw->refresh_hz = std::max(1, session.fps);
        raw->hdr_state = -1;
      }
    }

    [[maybe_unused]] const bool host_registered = [] {
      rust_linux_display_init({
        .begin_mutation = []() -> void * {
          auto mutation = display_target::leases().begin_mutation();
          return mutation ? new mutation_t {std::move(mutation)} : nullptr;
        },
        .end_mutation = [](void *mutation) {
          delete static_cast<mutation_t *>(mutation);
        },
        .set_mutation_unknown = [](void *mutation) {
          static_cast<mutation_t *>(mutation)->completion_unknown();
        },
        .fence_unknown_release = [] {
          display_target::leases().fence_unknown_release();
        },
        .get_capture_outputs = [](std::uint64_t timeout_ms, bool (*allowed)(), void *context, rust_write_bytes_t write) {
          const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeout_ms);
          write_strings(platf::display_names_for_restore(mem_type_e::unknown, deadline, allowed), context, write);
        },
        .get_display_names = [](void *context, rust_write_bytes_t write) {
          write_strings(platf::display_names(), context, write);
        },
        .load_snapshot = [](void *context, rust_write_bytes_t write) {
          const auto snapshot = statefile::load_linux_display_snapshot();
          if (snapshot) write_strings({*snapshot}, context, write);
          return snapshot.has_value();
        },
        .save_snapshot = [](const char *snapshot) {
          return statefile::save_linux_display_snapshot(snapshot ? std::optional<std::string> {snapshot} : std::nullopt);
        },
        .load_scale = [](const char *identity, double *scale) {
          const auto saved = statefile::load_virtual_display_scale(identity);
          if (saved) *scale = *saved;
          return saved.has_value();
        },
        .save_scale = [](const char *identity, double scale) {
          statefile::save_virtual_display_scale(identity, scale);
        },
        .clear_scales = statefile::clear_virtual_display_scales,
        .is_app_running = [] {
          return proc::proc.current_app_id() > 0;
        },
        .has_capture_owner = [] {
          return stream::session::has_capture_runtime_owner();
        },
        .has_remote_monitor = [] {
          return !remote_display_topology::instance().protected_remote_monitor_client_ids().empty();
        },
        // The stream query covers pending launches, startup, active capture and teardown. A
        // paused app can keep its managed identity after capture ends.
        .has_recovery_owner = [] {
          return stream::session::has_capture_runtime_owner() ||
                 proc::proc.current_app_id() > 0 ||
                 remote_display_topology::instance().has_live_managed_client_identity() ||
                 !remote_display_topology::instance().protected_remote_monitor_client_ids().empty() ||
                 nvhttp::has_remote_role_owner();
        },
        .try_lock_lifecycle = [] {
          return nvhttp::stream_lifecycle_mutex().try_lock();
        },
        .unlock_lifecycle = [] {
          nvhttp::stream_lifecycle_mutex().unlock();
        },
        .reserve_cleanup = []() -> void * {
          return new stream::session::cleanup_reservation_t;
        },
        .release_cleanup = [](void *reservation) {
          delete static_cast<stream::session::cleanup_reservation_t *>(reservation);
        },
        .complete_restored_cleanup = [] {
          remote_display_topology::instance().complete_restored_normal_game_cleanup();
        },
        .shutdown_topology = [] {
          remote_display_topology::instance().shutdown(true);
        },
        .is_gamescope_selected = [] {
#ifdef SUNSHINE_BUILD_GAMESCOPE
          return platf::gamescope_capture_selected();
#else
          return false;
#endif
        },
        .parse_request = parse_request,
      });
      return true;
    }();

    struct session_t {
      rtsp_stream::launch_session_t &session;
      std::string requested_output;
      rust_linux_display_session_t raw {};

      explicit session_t(rtsp_stream::launch_session_t &session):
          session(session),
          requested_output(session.output_name_override.value_or(config::video.output_name)) {
        const auto c_str = [](const std::string &value) {
          return value.c_str();
        };
        raw = {
          .context = &session,
          .id = session.id,
          .client_name = c_str(session.client_name),
          .client_uuid = c_str(session.client_uuid),
          .owner_uuid = c_str(session.normal_vdd_owner_uuid),
          .unique_id = c_str(session.unique_id),
          .mode = static_cast<std::uint8_t>(session.virtual_display_mode_override.value_or(config::video.virtual_display_mode)),
          .layout = static_cast<std::uint8_t>(session.virtual_display_layout_override.value_or(config::video.virtual_display_layout)),
          .client_virtual_override = static_cast<std::int8_t>(session.client_virtual_display_override ? *session.client_virtual_display_override : -1),
          .client_requests_virtual = session.client_requests_virtual_display,
          .output_name_override = session.output_name_override ? session.output_name_override->c_str() : nullptr,
          .requested_output = requested_output.c_str(),
          .hdr_requested = rtsp_stream::effective_hdr_requested(session),
          .hdr_capture_required = rtsp_stream::hdr_capture_required(session, config::video),
          .width = session.width,
          .height = session.height,
          .fps = session.fps,
          .override_width = session.resolution_override ? session.resolution_override->width : 0,
          .override_height = session.resolution_override ? session.resolution_override->height : 0,
          .client_display_mode_override = session.client_display_mode_override,
          .client_display_refresh_millihz = session.client_display_refresh_millihz,
          .virtual_display = session.virtual_display,
          .virtual_display_failed = session.virtual_display_failed,
          .recreated_on_demand = session.virtual_display_recreated_on_demand,
          .needs_resume_apply = session.virtual_display_needs_resume_apply,
          .force_sdr = session.force_sdr,
          .device_id = c_str(session.virtual_display_device_id),
          .hdr_enabled = static_cast<std::int8_t>(session.virtual_display_hdr_enabled ? *session.virtual_display_hdr_enabled : -1),
          .has_power_guard = session.display_power_guard != nullptr,
        };
      }

      void publish(const std::string &output_name = {}) {
        session.virtual_display = raw.virtual_display;
        session.virtual_display_failed = raw.virtual_display_failed;
        session.virtual_display_recreated_on_demand = raw.recreated_on_demand;
        session.virtual_display_needs_resume_apply = raw.needs_resume_apply;
        session.force_sdr = raw.force_sdr;
        if (!raw.device_id) session.virtual_display_device_id = raw.virtual_display ? output_name : std::string {};
        if (raw.hdr_enabled < 0) {
          session.virtual_display_hdr_enabled.reset();
        } else {
          session.virtual_display_hdr_enabled = raw.hdr_enabled != 0;
        }
        if (raw.ready_since == 1) session.virtual_display_ready_since.reset();
        if (raw.ready_since == 2) session.virtual_display_ready_since = std::chrono::steady_clock::now();
        if (raw.power_guard) session.display_power_guard = std::shared_ptr<void>(raw.power_guard, rust_display_power_release);
        if (raw.disable_mode_override) session.virtual_display_mode_override = config::video_t::virtual_display_mode_e::disabled;
        if (raw.set_output_override) session.output_name_override = output_name;
      }
    };

    std::optional<std::string> read_string(const std::function<bool(void *, rust_write_bytes_t)> &read) {
      std::string result;
      return read(&result, rust_write_string) ? std::make_optional(std::move(result)) : std::nullopt;
    }
  }  // namespace

  prepared_display_t prepare_session(rtsp_stream::launch_session_t &session, bool no_active_sessions, bool allow_display_changes) {
    session_t marshaled {session};
    prepared_display_t result;
    rust_linux_display_prepare(&marshaled.raw, no_active_sessions, allow_display_changes, &result.output_name, &result.error, rust_write_string);
    marshaled.publish(result.output_name);
    return result;
  }

  bool apply_session(rtsp_stream::launch_session_t &session) {
    session_t marshaled {session};
    const bool applied = rust_linux_display_apply(&marshaled.raw);
    marshaled.publish();
    return applied;
  }

  bool publish_current_session_state(rtsp_stream::launch_session_t &session) {
    session_t marshaled {session};
    const bool published = rust_linux_display_publish(&marshaled.raw);
    marshaled.publish();
    return published;
  }

  std::optional<display_device::EnumeratedDeviceList> enumerate_devices(display_device::DeviceEnumerationDetail detail) {
    const auto devices = read_string([&](void *context, rust_write_bytes_t write) {
      return rust_linux_display_enumerate(detail == display_device::DeviceEnumerationDetail::Full, context, write);
    });
    if (!devices) return std::nullopt;
    return nlohmann::json::parse(*devices).get<display_device::EnumeratedDeviceList>();
  }

  std::string enumerate_devices_json(display_device::DeviceEnumerationDetail detail) {
    const auto devices = enumerate_devices(detail);
    return devices ? nlohmann::json(*devices).dump() : "[]";
  }

  std::string capture_target(const std::string &requested_output) {
    std::string target;
    rust_linux_display_get_capture_target(requested_output.c_str(), &target, rust_write_string);
    return target;
  }

  std::optional<std::string> output_for_client(const std::string &client_uuid) {
    return read_string([&](void *context, rust_write_bytes_t write) {
      return rust_linux_display_get_client_output(client_uuid.c_str(), context, write);
    });
  }

  std::shared_ptr<void> acquire_display_power() {
    auto *hold = rust_display_power_acquire();
    return hold ? std::shared_ptr<void>(hold, rust_display_power_release) : nullptr;
  }

  void remote_resolve_mode(const std::string &client_uuid, remote_display_topology::mode_t &mode) {
    // Mirrors display_device::parse_configuration on the coordinator's effective copy
    const std::uint8_t policy = rtsp_stream::rtx_hdr_enabled(config::video) ? 0 :
                                config::video.dd.wa.dummy_plug_hdr10     ? 1 :
                                config::video.dd.hdr_option == config::video_t::dd_t::hdr_option_e::disabled ? 2 :
                                                                                                                 3;
    mode.hdr = rust_linux_display_remote_resolve_hdr(client_uuid.c_str(), mode.hdr, policy);
  }

  bool remote_apply_composed_topology(const std::vector<remote_display_topology::node_t> &nodes) {
    auto json = nlohmann::json::array();
    for (const auto &node : nodes) {
      json.push_back({
        {"id", node.id},
        {"device_id", node.device_id},
        {"preexisting", node.preexisting},
        {"physical", node.physical},
        {"primary", node.primary},
        {"x", node.x},
        {"y", node.y},
        {"configured_mode", {{"width", node.configured_mode.width}, {"height", node.configured_mode.height}, {"refresh_hz", node.configured_mode.refresh_hz}, {"hdr", node.configured_mode.hdr}}},
      });
    }
    return rust_linux_display_remote_apply(json.dump().c_str());
  }

  std::optional<std::string> remote_exact_capture_output(const std::string &client_uuid, const remote_display_topology::mode_t &mode) {
    return read_string([&](void *context, rust_write_bytes_t write) {
      return rust_linux_display_remote_get_capture_output(client_uuid.c_str(), mode.width, mode.height, mode.refresh_hz, mode.hdr, context, write);
    });
  }

  std::optional<display_target::observation_t> observe_exact_target(const display_target::descriptor_t &target) {
    if (target.platform != display_target::platform_e::linux_drm) return std::nullopt;
    rust_linux_display_mode_t mode {};
    std::string output;
    auto *hold = rust_linux_display_observe_target(target.kind == display_target::kind_e::shared_virtual, target.exact_id.c_str(), &mode, &output, rust_write_string);
    if (!hold) return std::nullopt;
    return display_target::observation_t {target, {mode.width, mode.height, mode.refresh_millihz, mode.hdr}, std::move(output), std::shared_ptr<void>(hold, rust_display_power_release)};
  }
}  // namespace platf::linux_display
