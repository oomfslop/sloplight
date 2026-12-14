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
#include <cmath>
#include <cstdio>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <format>
#include <functional>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <ranges>
#include <stop_token>
#include <string>
#include <string_view>
#include <thread>
#include <type_traits>
#include <unordered_map>
#include <utility>
#include <vector>

// lib includes
#include <boost/algorithm/string/predicate.hpp>
#include <boost/algorithm/string/trim.hpp>
#include <boost/property_tree/json_parser.hpp>
#include <boost/property_tree/ptree.hpp>
#include <boost/property_tree/xml_parser.hpp>

// local includes
#include "app_display_policy.h"
#include "audio.h"
#include "config.h"
#include "confighttp.h"
#include "host_stream_control.h"
#ifdef _WIN32
  #include "platform/windows/hotkey_manager.h"
#endif
#include "display_device.h"
#include "display_helper_integration.h"
#include "file_handler.h"
#include "globals.h"
#include "hardware_metrics.h"
#include "httpcommon.h"
#include "http_pairing_policy.h"
#include "nvhttp_pending_peer.h"
#include "virtual_display_scale.h"
#include "hdr_request_policy.h"
#include "logging.h"
#include "network.h"
#include "nvhttp.h"
#include "nvhttp_dispatch.h"
#include "power_action.h"
#include "remote_monitor_profile_policy.h"
#include "remote_display_topology.h"
#include "platform/common.h"
#include "pyrowave_protocol.h"
#include "state_storage.h"
#include "session_display_policy.h"
#include "single_flight.h"
#include "managed_app_focus.h"
#include "steam_process_tracker.h"
#ifdef _WIN32
  #include "platform/windows/desk_hold.h"
  #include "platform/windows/display.h"
  #include "platform/windows/dualsense_usbip_gamepad.h"
  #include "platform/windows/focus_utils.h"
  #include "platform/windows/frame_limiter.h"
  #include "platform/windows/misc.h"
  #include "platform/windows/virtual_display.h"
#elif defined(__linux__)
  #include "platform/linux/display.h"
  #include "platform/linux/frame_limiter.h"
  #include "platform/linux/routed_link.h"
  #include "platform/linux/mangohud_policy.h"
  #include "platform/linux/mangohud_state.h"
#endif

#include "rtsp.h"
#include "app_desk.h"
#include "app_launcher.h"
#include "keyboard_language.h"
#include "host_windows.h"
#include "rtsp_pending_policy.h"
#include "stream.h"
#include "system_tray.h"
#include "utility.h"
#include "uuid.h"
#include "video.h"

using namespace std::literals;

namespace nvhttp {

  namespace {
    std::optional<std::uint64_t> remote_owner_generation(const std::string &uuid, remote_session::role_e role) {
      std::uint64_t generation {};
      return rust_remote_get_owner_generation(uuid.c_str(), static_cast<std::uint8_t>(role), &generation) ? std::make_optional(generation) : std::nullopt;
    }

    bool forget_remote_owner(const std::string &uuid, remote_session::role_e role, std::uint64_t generation) {
      return rust_remote_forget_owner(uuid.c_str(), static_cast<std::uint8_t>(role), generation);
    }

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

  void notify_remote_monitor_released(const std::string_view client_uuid, const std::uint64_t generation) {
    forget_remote_owner(std::string {client_uuid}, remote_session::role_e::monitor, generation);
  }

  bool has_remote_role_owner() {
    return rust_remote_has_owners();
  }

  void reconcile_remote_monitor_owners() {
    rust_remote_reconcile_monitor_owners([](rust_str_t client, std::uint64_t generation) {
      return remote_session::monitor_runtime_snapshot({client.data, client.length}, generation).accepted;
    });
  }

  namespace fs = std::filesystem;
  namespace pt = boost::property_tree;

#ifdef _WIN32
  namespace {
    bool remote_device_id_equals(const std::string &lhs, const std::string &rhs) {
      return !lhs.empty() && !rhs.empty() && boost::iequals(lhs, rhs);
    }

    int remote_refresh_hz(const display_device::FloatingPoint &refresh) {
      if (const auto *ratio = std::get_if<display_device::Rational>(&refresh)) {
        return ratio->m_denominator == 0 ? 0 : static_cast<int>(std::lround(static_cast<double>(ratio->m_numerator) / ratio->m_denominator));
      }
      if (const auto *value = std::get_if<double>(&refresh)) {
        return static_cast<int>(std::lround(*value));
      }
      return 0;
    }

    void refresh_remote_monitor_baseline(const bool extend_active_stream) {
      const auto devices = display_helper_integration::enumerate_devices(display_device::DeviceEnumerationDetail::Minimal);
      if (!devices) return;
      const auto active_stream_output = extend_active_stream ? config::get_active_output_name() : std::string {};
      const bool active_stream_uses_virtual =
        !active_stream_output.empty() && VDISPLAY::is_virtual_display_output(active_stream_output);
      const auto managed_client_ids = remote_display_topology::instance().managed_client_identity_ids();
      std::vector<std::string> managed_device_ids;
      if (active_stream_uses_virtual) {
        for (const auto &client_id : managed_client_ids) {
          if (const auto resolved = VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId(client_id, active_stream_output, {}, false)) {
            managed_device_ids.push_back(*resolved);
          }
        }
      }
      std::string active_client;
      std::uint64_t active_vdd_token;
      rust_process_get_active_game(&active_vdd_token, &active_client, rust_write_string);
      std::vector<remote_display_topology::node_t> baseline;
      for (const auto &device : *devices) {
        if (device.m_device_id.empty() || device.m_display_name.empty() || !device.m_info) continue;
        const bool is_virtual = VDISPLAY::is_virtual_display_output(device.m_device_id);
        if (is_virtual) {
          // A virtual output is a baseline anchor only when another stream is
          // actively capturing that exact output. First-connection Remote
          // Monitor deliberately ignores global virtual-display preferences.
          if (!active_stream_uses_virtual ||
              (!remote_device_id_equals(device.m_device_id, active_stream_output) &&
               !boost::iequals(device.m_display_name, active_stream_output))) continue;
          if (std::any_of(managed_device_ids.begin(), managed_device_ids.end(), [&](const auto &managed_id) {
                return remote_device_id_equals(managed_id, device.m_device_id);
              })) continue;
        } else if (active_stream_uses_virtual) {
          // An existing virtual stream defines the desktop being extended;
          // do not reintroduce physical outputs that it intentionally replaced.
          continue;
        }
        remote_display_topology::node_t node;
        const bool owner_already_managed = std::find(managed_client_ids.begin(), managed_client_ids.end(), active_client) != managed_client_ids.end();
        node.id = is_virtual && !active_client.empty() ?
                    active_client + (owner_already_managed ? ":streamed" : "") :
                    device.m_device_id;
        node.device_id = device.m_device_id;
        node.label = device.m_friendly_name.empty() ? device.m_display_name : device.m_friendly_name;
        node.preexisting = true;
        node.physical = !is_virtual;
        node.active = true;
        node.primary = device.m_info->m_primary;
        node.x = device.m_info->m_origin_point.m_x;
        node.y = device.m_info->m_origin_point.m_y;
        node.configured_mode = {
          .width = static_cast<int>(device.m_info->m_resolution.m_width),
          .height = static_cast<int>(device.m_info->m_resolution.m_height),
          .refresh_hz = remote_refresh_hz(device.m_info->m_refresh_rate),
          .hdr = device.m_info->m_hdr_state.value_or(display_device::HdrState::Disabled) == display_device::HdrState::Enabled,
        };
        baseline.push_back(std::move(node));
      }
      remote_display_topology::instance().set_physical_baseline(std::move(baseline));
    }

    bool apply_remote_monitor_composition(const std::vector<remote_display_topology::node_t> &nodes) {
      auto topology = display_helper_integration::capture_physical_topology();
      if (!topology) return false;
      std::map<std::string, display_device::Point> monitor_positions;
      std::string primary_device;

      auto has_device = [&topology](const std::string &id) {
        return std::any_of(topology->begin(), topology->end(), [&id](const auto &group) {
          return std::any_of(group.begin(), group.end(), [&id](const auto &candidate) { return remote_device_id_equals(candidate, id); });
        });
      };
      for (const auto &node : nodes) {
        std::string device_id = node.device_id.empty() ? node.id : node.device_id;
        if (!node.physical && !node.preexisting) {
          const auto resolved = VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId(node.id, {}, {}, false);
          if (!resolved) return false;
          device_id = *resolved;
        }
        if (!has_device(device_id)) topology->push_back({device_id});
        monitor_positions.emplace(device_id, display_device::Point {node.x, node.y});
        if (node.primary) primary_device = device_id;
      }
      return display_helper_integration::apply_remote_composed_topology({
        {"topology", *topology},
        {"monitor_positions", monitor_positions},
        {"primary_device", primary_device},
      });
    }

    std::optional<remote_display_topology::mode_t> remote_monitor_observed_geometry(const std::string &client_uuid) {
      const auto expected = VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId(client_uuid, {}, {}, false);
      const auto devices = display_helper_integration::enumerate_devices(display_device::DeviceEnumerationDetail::Minimal);
      if (!expected || !devices) return std::nullopt;
      std::optional<remote_display_topology::mode_t> result;
      for (const auto &device : *devices) {
        if (!remote_device_id_equals(device.m_device_id, *expected) || !device.m_info || device.m_display_name.empty()) continue;
        if (result) return std::nullopt;
        const auto width = static_cast<int>(device.m_info->m_resolution.m_width);
        const auto height = static_cast<int>(device.m_info->m_resolution.m_height);
        const auto refresh = remote_refresh_hz(device.m_info->m_refresh_rate);
        if (width <= 0 || height <= 0 || refresh <= 0) return std::nullopt;
        result = remote_display_topology::mode_t {width, height, refresh, false};
      }
      return result;
    }

    std::optional<std::string> remote_monitor_exact_capture_output(
      const std::string &client_uuid,
      const remote_display_topology::mode_t &mode
    ) {
      const auto expected_device = VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId(client_uuid, {}, {}, false);
      if (!expected_device) return std::nullopt;
      const auto devices = display_helper_integration::enumerate_devices(display_device::DeviceEnumerationDetail::Minimal);
      if (!devices) return std::nullopt;
      const auto capture_outputs = platf::display_names(platf::mem_type_e::dxgi);
      for (const auto &device : *devices) {
        if (!remote_device_id_equals(device.m_device_id, *expected_device) || !device.m_info || device.m_display_name.empty()) continue;
        const auto refresh = remote_refresh_hz(device.m_info->m_refresh_rate);
        if (static_cast<int>(device.m_info->m_resolution.m_width) != mode.width ||
            static_cast<int>(device.m_info->m_resolution.m_height) != mode.height || refresh != mode.refresh_hz) {
          return std::nullopt;
        }
        const auto output = std::find_if(capture_outputs.begin(), capture_outputs.end(), [&](const auto &candidate) {
          return remote_device_id_equals(candidate, device.m_display_name);
        });
        if (output != capture_outputs.end()) {
          // A user HDR preference is not proof of the effective DXGI capture
          // color state. Wait briefly for the exact target to settle.
          for (int attempt = 0; attempt < 30; ++attempt) {
            const auto hdr = platf::dxgi::capture_output_hdr_state(*output);
            if (hdr && *hdr == mode.hdr) return *output;
            std::this_thread::sleep_for(std::chrono::milliseconds(100));
          }
          return std::nullopt;
        }
        return std::nullopt;
      }
      return std::nullopt;
    }

    void register_remote_monitor_runtime() {
      // Exact helper/native quiescence is retained through pending/capture teardown.
      remote_session::register_exact_target_probe([](const display_target::descriptor_t &target) -> std::optional<display_target::observation_t> {
        if (target.platform != display_target::platform_e::windows_device || target.exact_id.empty()) return std::nullopt;
        rust_display_mode_t mode {};
        std::string output;
        const auto *hold = rust_display_observe_target(
          target.kind == display_target::kind_e::shared_virtual, target.exact_id.c_str(), http::shared_virtual_display_guid_snapshot().c_str(), &mode,
          [](void *context, rust_write_bytes_t write) {
            for (const auto &name : platf::display_names(platf::mem_type_e::dxgi)) {
              write(context, reinterpret_cast<const std::uint8_t *>(name.data()), name.size());
            }
          },
          [] {
            display_target::leases().fence_unknown_release();
          },
          &output, rust_write_string
        );
        if (!hold) return std::nullopt;
        return display_target::observation_t {target, {mode.width, mode.height, mode.refresh_millihz, mode.hdr}, std::move(output), std::shared_ptr<void>(const_cast<void *>(hold), [](void *hold) {
          rust_display_borrow_release(hold);
        })};
      });
      remote_display_topology::instance().set_runtime_callbacks({
        .create_or_reclaim = [](const std::string &client_uuid, const std::string &client_label, const remote_display_topology::mode_t &mode) {
          if (!VDISPLAY::ensure_driver_is_ready()) return false;
          const auto stable_uuid = VDISPLAY::virtualDisplayUuidFromStableId(client_uuid);
          GUID guid {};
          std::memcpy(&guid, stable_uuid.b8, sizeof(guid));
          return VDISPLAY::createVirtualDisplay(
            client_uuid.c_str(), client_label.c_str(), nullptr,
            static_cast<std::uint32_t>(mode.width), static_cast<std::uint32_t>(mode.height),
            static_cast<std::uint32_t>(mode.refresh_hz * 1000), guid,
            static_cast<std::uint32_t>(mode.refresh_hz * 1000), false, 1, mode.hdr, true, true
          ).has_value();
        },
        .apply_composed_topology = apply_remote_monitor_composition,
        .observe_shared_mode = remote_monitor_observed_geometry,
        .finalize_mode = [](const std::string &client_uuid, remote_display_topology::mode_t &mode, bool allow_mutation) {
          const auto device = VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId(client_uuid, {}, {}, false);
          const bool verified = device && display_helper_integration::apply_remote_monitor_hdr_state(*device, mode.hdr, allow_mutation);
          if (!verified) {
            BOOST_LOG(warning) << "Remote Monitor: requested target HDR state could not be verified.";
            // Neither HDR nor SDR may be published from an unverified state.
            return false;
          }
          return true;
        },
        .exact_target_has_current_mode_and_dxgi = remote_monitor_exact_capture_output,
        .remove_owned_display = [](const std::string &client_uuid) {
          const auto stable_uuid = VDISPLAY::virtualDisplayUuidFromStableId(client_uuid);
          GUID guid {};
          std::memcpy(&guid, stable_uuid.b8, sizeof(guid));
          return VDISPLAY::removeVirtualDisplay(guid);
        },
        .client_identity_capacity = [] { return static_cast<std::size_t>(config::video.virtual_display_max_clients); },
        .terminate_owned_display = [](const std::string &client_uuid) {
          const auto stable_uuid = VDISPLAY::virtualDisplayUuidFromStableId(client_uuid);
          GUID guid {};
          std::memcpy(&guid, stable_uuid.b8, sizeof(guid));
          // This native removal cancels recovery for this exact screen. It
          // neither depends on restoring the desktop nor removes peer screens.
          const bool removed = VDISPLAY::removeVirtualDisplay(guid);
          if (!removed) {
            BOOST_LOG(error) << "Remote Monitor: terminal screen removal failed for client '" << client_uuid
                             << "'; ownership retained for retry.";
          }
          return removed;
        },
      });
      remote_display_topology::instance().set_plaintext_rtsp_warning_provider([](const std::string &) {
        return rtsp_stream::plaintext_route_warning();
      });
      remote_session::register_monitor_runtime_hooks({
        .activate_or_resume = [](std::string_view uuid, std::string_view label, std::string_view requested_mode, bool hdr_requested, std::uint64_t generation) -> remote_session::monitor_runtime_state_t {
          remote_display_topology::mode_t mode;
          if (std::sscanf(std::string {requested_mode}.c_str(), "%dx%d@%d", &mode.width, &mode.height, &mode.refresh_hz) != 3 ||
              mode.width <= 0 || mode.height <= 0 || mode.refresh_hz <= 0) {
            return remote_session::monitor_runtime_state_t {.retryable = true, .error = "Remote Monitor requested an invalid display mode."};
          }
          mode.hdr = hdr_requested;
          refresh_remote_monitor_baseline(has_stream_session_activity());
          const auto state = remote_display_topology::instance().activate_or_resume(std::string {uuid}, std::string {label}, mode, generation);
          return {.accepted = state.accepted, .ready = state.ready, .retryable = state.retryable, .output = state.output, .error = state.error, .hdr_enabled = state.hdr_enabled};
        },
        .snapshot = [](std::string_view uuid, std::uint64_t generation) {
          const auto state = remote_display_topology::instance().snapshot(std::string {uuid}, generation);
          return remote_session::monitor_runtime_state_t {.accepted = state.accepted, .ready = state.ready, .retryable = state.retryable, .output = state.output, .error = state.error, .hdr_enabled = state.hdr_enabled};
        },
        .explicit_release = [](std::string_view uuid, std::uint64_t generation, std::string_view reason) {
          const bool released = remote_display_topology::instance().explicit_release(std::string {uuid}, generation, std::string {reason});
          if (!released) {
            BOOST_LOG(warning) << "Remote Monitor: release incomplete for client '" << uuid
                               << "' (generation=" << generation << ", reason=" << reason
                               << "); ownership retained for retry.";
          }
          return released;
        },
        .transport_lost = [](std::string_view uuid, std::uint64_t generation) {
          remote_display_topology::instance().transport_lost(std::string {uuid}, generation);
        },
        .unpair = [](std::string_view uuid) { remote_display_topology::instance().unpair_client(std::string {uuid}); },
        .shutdown = [] { remote_display_topology::instance().shutdown(); },
      });
    }
  }  // namespace
#elif defined(__linux__)
  namespace {
    int linux_remote_refresh_hz(const display_device::FloatingPoint &refresh) {
      if (const auto *ratio = std::get_if<display_device::Rational>(&refresh)) {
        return ratio->m_denominator == 0 ? 0 : static_cast<int>(std::lround(static_cast<double>(ratio->m_numerator) / ratio->m_denominator));
      }
      if (const auto *value = std::get_if<double>(&refresh)) {
        return static_cast<int>(std::lround(*value));
      }
      return 0;
    }

    int linux_remote_logical_dimension(const unsigned int pixels, const display_device::FloatingPoint &scale) {
      double factor = 1.0;
      if (const auto *ratio = std::get_if<display_device::Rational>(&scale)) {
        if (ratio->m_denominator != 0) {
          factor = static_cast<double>(ratio->m_numerator) / ratio->m_denominator;
        }
      } else if (const auto *value = std::get_if<double>(&scale)) {
        factor = *value;
      }
      return static_cast<int>(std::lround(pixels / std::max(factor, 0.01)));
    }

    void refresh_remote_monitor_baseline(const bool extend_active_stream) {
      const auto devices = display_helper_integration::enumerate_devices(
        display_device::DeviceEnumerationDetail::Full
      );
      if (!devices) {
        return;
      }

      const auto active_stream_output = extend_active_stream ? config::get_active_output_name() : std::string {};
      const bool active_stream_uses_private =
        !active_stream_output.empty() && rust_linux_display_is_private_output(active_stream_output.c_str());
      const auto managed_client_ids = remote_display_topology::instance().managed_client_identity_ids();
      std::vector<std::string> managed_outputs;
      managed_outputs.reserve(managed_client_ids.size());
      for (const auto &client_id : managed_client_ids) {
        if (const auto output = platf::linux_display::output_for_client(client_id)) {
          managed_outputs.push_back(*output);
        }
      }

      std::string active_client;
      std::uint64_t active_vdd_token;
      rust_process_get_active_game(&active_vdd_token, &active_client, rust_write_string);
      std::vector<remote_display_topology::node_t> baseline;
      for (const auto &device : *devices) {
        if (device.m_device_id.empty() || device.m_display_name.empty() || !device.m_info) {
          continue;
        }
        const bool is_private = rust_linux_display_is_private_output(device.m_device_id.c_str());
        if (is_private) {
          // Coordinator-managed normal/Remote Monitor identities are emitted by
          // compose_locked(). Only an older or shared private stream that is not
          // in the coordinator remains a pre-existing baseline anchor.
          if (!active_stream_uses_private || (device.m_device_id != active_stream_output && device.m_display_name != active_stream_output) || std::find(managed_outputs.begin(), managed_outputs.end(), device.m_device_id) != managed_outputs.end()) {
            continue;
          }
        } else if (active_stream_uses_private) {
          // An existing private stream defines the desktop being extended; do
          // not expose physical outputs that its exclusive policy hid.
          continue;
        }

        remote_display_topology::node_t node;
        const bool owner_already_managed =
          std::find(managed_client_ids.begin(), managed_client_ids.end(), active_client) != managed_client_ids.end();
        node.id = is_private && !active_client.empty() ?
                    active_client + (owner_already_managed ? ":streamed" : "") :
                    device.m_device_id;
        node.device_id = device.m_device_id;
        node.label = device.m_friendly_name.empty() ? device.m_display_name : device.m_friendly_name;
        node.preexisting = true;
        node.physical = !is_private;
        node.active = true;
        node.primary = device.m_info->m_primary;
        node.x = device.m_info->m_origin_point.m_x;
        node.y = device.m_info->m_origin_point.m_y;
        node.configured_mode = {
          .width = static_cast<int>(device.m_info->m_resolution.m_width),
          .height = static_cast<int>(device.m_info->m_resolution.m_height),
          .refresh_hz = linux_remote_refresh_hz(device.m_info->m_refresh_rate),
          .hdr = device.m_info->m_hdr_state.value_or(display_device::HdrState::Disabled) == display_device::HdrState::Enabled,
        };
        node.layout_width = linux_remote_logical_dimension(
          device.m_info->m_resolution.m_width,
          device.m_info->m_resolution_scale
        );
        node.layout_height = linux_remote_logical_dimension(
          device.m_info->m_resolution.m_height,
          device.m_info->m_resolution_scale
        );
        baseline.push_back(std::move(node));
      }
      remote_display_topology::instance().set_physical_baseline(std::move(baseline));
    }

    void register_remote_monitor_runtime() {
      remote_session::register_exact_target_probe(platf::linux_display::observe_exact_target);
      remote_display_topology::instance().set_runtime_callbacks({
        .create_or_reclaim = [](const std::string &client_uuid, const std::string &, const remote_display_topology::mode_t &) {
          return rust_linux_display_remote_reserve(client_uuid.c_str());
        },
        .resolve_mode = platf::linux_display::remote_resolve_mode,
        .apply_composed_topology = platf::linux_display::remote_apply_composed_topology,
        .exact_target_has_current_mode_and_dxgi = platf::linux_display::remote_exact_capture_output,
        .remove_owned_display = [](const std::string &client_uuid) {
          return rust_linux_display_remote_remove(client_uuid.c_str());
        },
        .client_identity_capacity = [] {
          return std::min(static_cast<std::size_t>(config::video.virtual_display_max_clients), rust_linux_display_get_client_capacity());
        },
      });
      remote_display_topology::instance().set_plaintext_rtsp_warning_provider([](const std::string &) {
        return rtsp_stream::plaintext_route_warning();
      });
      remote_session::register_monitor_runtime_hooks({
        .activate_or_resume = [](std::string_view uuid, std::string_view label, std::string_view requested_mode, const bool hdr_requested, std::uint64_t generation) -> remote_session::monitor_runtime_state_t {
          remote_display_topology::mode_t mode;
          if (std::sscanf(std::string {requested_mode}.c_str(), "%dx%d@%d", &mode.width, &mode.height, &mode.refresh_hz) != 3 || mode.width <= 0 || mode.height <= 0 || mode.refresh_hz <= 0) {
            return remote_session::monitor_runtime_state_t {.retryable = true, .error = "Remote Monitor requested an invalid display mode."};
          }
          mode.hdr = hdr_requested;
          refresh_remote_monitor_baseline(has_stream_session_activity());
          const auto state = remote_display_topology::instance().activate_or_resume(
            std::string {uuid},
            std::string {label},
            mode,
            generation
          );
          return {.accepted = state.accepted, .ready = state.ready, .retryable = state.retryable, .output = state.output, .error = state.error, .hdr_enabled = state.hdr_enabled};
        },
        .snapshot = [](std::string_view uuid, std::uint64_t generation) {
          const auto state = remote_display_topology::instance().snapshot(std::string {uuid}, generation);
          return remote_session::monitor_runtime_state_t {.accepted = state.accepted, .ready = state.ready, .retryable = state.retryable, .output = state.output, .error = state.error, .hdr_enabled = state.hdr_enabled};
        },
        .explicit_release = [](std::string_view uuid, std::uint64_t generation, std::string_view reason) {
          return remote_display_topology::instance().explicit_release(std::string {uuid}, generation, std::string {reason});
        },
        .transport_lost = [](std::string_view uuid, std::uint64_t generation) {
          remote_display_topology::instance().transport_lost(std::string {uuid}, generation);
        },
        .unpair = [](std::string_view uuid) {
          remote_display_topology::instance().unpair_client(std::string {uuid});
        },
        .shutdown = [] {
          remote_display_topology::instance().shutdown(
            rust_linux_display_is_preserving_for_shutdown()
          );
        },
      });
    }
  }  // namespace
#endif




#ifdef _WIN32
  namespace {
    void log_http_encoder_capabilities(
      const video::advertised_encoder_capabilities_t &caps,
      bool probe_complete,
      std::string_view adapter_identity,
      std::string_view reason
    ) {
      if (!debug.open_record()) {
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

    bool display_helper_session_available() {
      if (platf::is_running_as_system()) {
        return true;
      }
      HANDLE user_token = platf::retrieve_users_token(false);
      const bool available = (user_token != nullptr);
      if (user_token) {
        CloseHandle(user_token);
      }
      return available;
    }

    bool has_active_virtual_display() {
      const auto virtual_displays = VDISPLAY::enumerateVirtualDisplays();
      return std::any_of(
        virtual_displays.begin(),
        virtual_displays.end(),
        [](const VDISPLAY::VirtualDisplayInfo &info) {
          return info.is_active;
        }
      );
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

    void cleanup_virtual_display_state(const bool force_display_restore = false) {
      stream::session::cleanup_reservation_t cleanup_reservation;
      const bool has_active_display = has_active_virtual_display();
      const bool has_retained_probe_display = VDISPLAY::has_retained_ensure_display();
      if (!has_active_display && !has_retained_probe_display) {
        if (force_display_restore) {
          (void) display_helper_integration::revert();
          return;
        }
        BOOST_LOG(debug) << "Skipping virtual display cleanup after cancel because no active virtual display exists.";
        return;
      }
      if (!has_active_display) {
        BOOST_LOG(info) << "Removing retained encoder-probe virtual display after cancel.";
        VDISPLAY::cleanup_retained_ensure_display();
        return;
      }
      (void) rust_display_cleanup("cancel", force_display_restore || config::video.dd.config_revert_on_disconnect, nullptr, false);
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

    // Same idleness test as has_active_or_stopping_stream_session() minus the
    // generic cleanup-reservation term. Teardown-path callers hold a reservation
    // across their whole request, so that term reports their own frame as
    // activity and makes the predicate unconditionally true; launch()/resume()
    // teardown guards are reservation-insensitive for the same reason. A
    // concurrent virtual-display cleanup is still honoured, double-sampled
    // around the activity snapshot to close the same handoff.
    bool has_stream_session_activity_or_display_cleanup() {
      if (rust_display_is_cleanup_in_progress()) {
        return true;
      }
      if (has_stream_session_activity()) {
        return true;
      }
      return rust_display_is_cleanup_in_progress();
    }

    void cleanup_virtual_display_if_idle_locked() {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      try {
        remote_display_topology::instance().release_drained_normal_game_identities();
        reconcile_remote_monitor_owners();
        if (has_stream_session_activity_or_display_cleanup()) {
          BOOST_LOG(info) << "Skipping virtual display cleanup because a streaming session is active or stopping.";
          return;
        }

        // The shared finalizer also retries configured physical restoration
        // for a paused normal owner without granting generic display cleanup.
        // Re-run it after each owner release so the final release consumes a
        // queued app REVERT exactly once. If no shared finalization is armed,
        // fall back to the bounded cancel cleanup path.
        if (stream::session::finalize_shared_runtime_if_idle("managed_display_owner_release")) {
          return;
        }
        if (!remote_display_topology::instance().generic_virtual_display_cleanup_allowed()) {
          BOOST_LOG(info) << "Deferring virtual display cleanup until the remaining managed client display sessions release ownership.";
          return;
        }

        cleanup_virtual_display_state(rust_process_consume_deferred_revert());
      } catch (const std::exception &e) {
        BOOST_LOG(warning) << "Virtual display cleanup failed: " << e.what();
      } catch (...) {
        BOOST_LOG(warning) << "Virtual display cleanup failed with an unknown exception.";
      }
    }

    void cleanup_virtual_display_if_idle() {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      // Serialize the final owner check through cleanup and exclude a
      // concurrent RTSP start. Callers already holding the lifecycle
      // gate must use cleanup_virtual_display_if_idle_locked().
      std::unique_lock<std::mutex> lifecycle_lock(stream_lifecycle_mutex());
      cleanup_virtual_display_if_idle_locked();
    }

  }  // namespace
#endif

#ifdef __linux__
  namespace {
    void cleanup_virtual_display_if_idle_locked() {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      try {
        remote_display_topology::instance().release_drained_normal_game_identities();
        reconcile_remote_monitor_owners();
        if (has_stream_session_activity()) {
          BOOST_LOG(info) << "Skipping Linux private-display cleanup because a streaming session is active or stopping.";
          return;
        }
        if (stream::session::finalize_shared_runtime_if_idle("managed_display_owner_release")) {
          return;
        }
        if (remote_display_topology::instance().has_live_managed_client_identity()) {
          BOOST_LOG(info) << "Deferring Linux private-display cleanup until the remaining managed client identities release ownership.";
          return;
        }
        (void) rust_linux_display_revert();
      } catch (const std::exception &error) {
        BOOST_LOG(warning) << "Linux private-display cleanup failed: " << error.what();
      } catch (...) {
        BOOST_LOG(warning) << "Linux private-display cleanup failed with an unknown exception.";
      }
    }

    void cleanup_virtual_display_if_idle() {
      host_stream_control::activity_guard_t activity;
      if (!activity) return;
      std::unique_lock<std::mutex> lifecycle_lock(stream_lifecycle_mutex());
      cleanup_virtual_display_if_idle_locked();
    }
  }  // namespace
#endif

  struct named_cert_t {
    std::string name;
    std::string uuid;
    std::string hdr_profile;
    std::string display_mode;
    std::string output_name_override;
    std::string virtual_display_mode;
    std::string virtual_display_layout;
    bool always_use_virtual_display = false;
    bool requested_resolution_only = true;
    bool enabled = true;
    bool allow_sleep = false;
    bool allow_clipboard = false;
    bool allow_windows = false;
    bool allow_admin = false;
    bool prefer_10bit_sdr = false;
    std::int64_t last_seen = 0;
    std::unordered_map<std::string, std::string> config_overrides;
  };

  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE_WITH_DEFAULT(named_cert_t, name, uuid, hdr_profile, display_mode, output_name_override, virtual_display_mode, virtual_display_layout, always_use_virtual_display, requested_resolution_only, enabled, allow_sleep, allow_clipboard, allow_windows, allow_admin, prefer_10bit_sdr, last_seen, config_overrides)

  namespace {
    std::int64_t now_seconds() {
      return std::chrono::duration_cast<std::chrono::seconds>(
               std::chrono::system_clock::now().time_since_epoch()
      )
        .count();
    }

    class request_peer_t final: public pending_peer_t, public std::enable_shared_from_this<request_peer_t> {
    public:
      explicit request_peer_t(std::shared_ptr<http_server::request_t> request):
          request(std::move(request)) {}

      void start(std::chrono::steady_clock::time_point deadline, std::function<void(pending_peer_end_e)> on_end) override {
        {
          std::lock_guard lock(mutex);
          this->deadline = deadline;
          this->on_end = std::move(on_end);
        }
        request->watch(std::chrono::ceil<std::chrono::milliseconds>(deadline - std::chrono::steady_clock::now()), [weak = weak_from_this()](bool expired) {
          if (auto self = weak.lock()) {
            self->end(expired ? pending_peer_end_e::expired : pending_peer_end_e::disconnected);
          }
        });
      }

      void prepare(std::function<void(bool)> on_ready) override {
        std::function<void(pending_peer_end_e)> ended;
        auto reason = pending_peer_end_e::disconnected;
        bool ready = false;
        {
          std::lock_guard lock(mutex);
          if (!stopped && !claimed) {
            if (std::chrono::steady_clock::now() >= deadline) {
              reason = pending_peer_end_e::expired;
              ended = end_locked();
            } else if (!request->connected()) {
              ended = end_locked();
            } else {
              ready = true;
            }
          }
        }
        if (ended) ended(reason);
        on_ready(ready);
      }

      bool connected() override {
        std::lock_guard lock(mutex);
        if (stopped || claimed || std::chrono::steady_clock::now() >= deadline || !request->connected()) return false;
        claimed = true;
        return true;
      }

      void stop() override {
        std::lock_guard lock(mutex);
        end_locked();
      }

    private:
      void end(pending_peer_end_e reason) {
        std::function<void(pending_peer_end_e)> ended;
        {
          std::lock_guard lock(mutex);
          if (claimed) return;
          ended = end_locked();
        }
        if (ended) ended(reason);
      }

      // Invoked after unlocking so the callback cannot invert the admission/transport lock order.
      std::function<void(pending_peer_end_e)> end_locked() {
        if (stopped) return {};
        stopped = true;
        return std::move(on_end);
      }

      std::shared_ptr<http_server::request_t> request;
      std::function<void(pending_peer_end_e)> on_end;
      std::chrono::steady_clock::time_point deadline;
      std::mutex mutex;
      bool stopped = false;
      bool claimed = false;
    };

    // Null under FRESH_STATE, which persists nothing. Call before locking the state.
    const rust_state_paths_t *get_persisted_paths(rust_state_paths_t &paths) {
      if (config::sunshine.flags[config::flag::FRESH_STATE]) {
        return nullptr;
      }
      statefile::migrate_recent_state_keys();
      paths = statefile::paths();
      return &paths;
    }

    std::vector<named_cert_t> get_clients() {
      std::string json;
      rust_clients_list(&json, rust_write_string);
      auto clients = nlohmann::json::parse(json).get<std::vector<named_cert_t>>();
      for (auto &client : clients) {
        std::unordered_map<std::string, std::string> normalized_overrides;
        config::merge_config_overrides(normalized_overrides, client.config_overrides);
        client.config_overrides = std::move(normalized_overrides);
      }
      return clients;
    }

    nlohmann::json get_layout() {
      std::string layout;
      rust_clients_get_layout(&layout, rust_write_string);
      try {
        return nlohmann::json::parse(layout);
      } catch (...) {
        return nlohmann::json {};
      }
    }
  }  // namespace

  // Serialize layout writes with pairing removal, including the coordinator
  // update, so a validated concurrent PUT cannot resurrect a removed UUID.
  std::mutex display_layout_mutex;
  std::atomic<uint32_t> session_id_counter;

  using args_t = http_server::headers_t;
  using resp_https_t = std::shared_ptr<http_server::response_t>;
  using req_https_t = std::shared_ptr<http_server::request_t>;

  // A GameStream XML reply, built with boost::property_tree style puts
  struct reply_t {
    nlohmann::ordered_json tree = nlohmann::ordered_json::object();

    void put(std::string_view path, nlohmann::ordered_json value) {
      auto *node = &tree;
      for (const auto part : std::views::split(path, '.')) {
        node = &(*node)[std::string(part.begin(), part.end())];
      }
      *node = std::move(value);
    }

    void send(const req_https_t &request, std::uint64_t resume_trace = 0) const {
      rust_nvhttp_reply(request->get_handle(), tree.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace).c_str(), resume_trace);
    }
  };

  std::string get_arg(const args_t &args, const char *name, const char *default_value = nullptr) {
    auto it = args.find(name);
    if (it == std::end(args)) {
      if (default_value != nullptr) {
        return std::string(default_value);
      }

      throw std::out_of_range(name);
    }
    return it->second;
  }

  bool save_state() {
    rust_state_paths_t storage;
    const auto paths = get_persisted_paths(storage);
    if (!paths) {
      return true;
    }
    // Keep every persisted snapshot ordered with load_state(): state first,
    // then client. A metadata save that began before a disable/unpair must not
    // write an older authorization snapshot after that revocation is saved.
    std::lock_guard<std::mutex> state_lock(statefile::state_mutex());
    if (!rust_clients_save(paths)) {
      return false;
    }
#ifdef _WIN32
    const auto guid = http::shared_virtual_display_guid_snapshot();
    const auto &vibeshine_path = statefile::vibeshine_state_path();
    pt::ptree vibeshine_tree;
    if (!guid.empty() && statefile::load_json_for_update(vibeshine_path, vibeshine_tree)) {
      vibeshine_tree.put("root.shared_virtual_display_guid", guid);
      try {
        statefile::write_json_atomic(vibeshine_path, vibeshine_tree);
      } catch (const std::exception &e) {
        BOOST_LOG(error) << "Couldn't write "sv << vibeshine_path << ": "sv << e.what();
      }
    }
#endif
    return true;
  }

  bool load_state() {
    statefile::migrate_recent_state_keys();
    std::lock_guard layout_lock(display_layout_mutex);
    std::lock_guard<std::mutex> state_lock(statefile::state_mutex());
    const auto paths = statefile::paths();
    std::string layout;
    const auto loaded = rust_clients_load(&paths, http::credentials_created_this_run, &http::unique_id, &layout, rust_write_string);
    if (!loaded) {
      return false;
    }
#ifdef _WIN32
    std::string shared_virtual_display_guid;
    pt::ptree vibeshine_tree;
    if (loaded == 1) {
      if (statefile::load_json(statefile::vibeshine_state_path(), vibeshine_tree) == statefile::json_load_result_e::loaded) {
        shared_virtual_display_guid = vibeshine_tree.get("root.shared_virtual_display_guid", "");
      } else {
        BOOST_LOG(warning) << "Couldn't read "sv << statefile::vibeshine_state_path() << ": state is unavailable"sv;
      }
    }
    http::set_shared_virtual_display_guid(shared_virtual_display_guid);
#endif
    try {
      remote_display_topology::instance().set_layout(remote_display_topology::normalize_layout(nlohmann::json::parse(layout)));
    } catch (...) {
      remote_display_topology::instance().set_layout(remote_display_topology::normalize_layout(nlohmann::json {}));
    }
    return true;
  }

  bool is_placeholder_client_name(const std::string &name) {
    return pairing_policy::is_placeholder_client_name(name);
  }

  std::string display_client_name_for_session(const std::string &paired_name, const std::string &device_name, const std::string &host_name) {
    return pairing_policy::display_client_name(paired_name, device_name, host_name);
  }

  bool add_authorized_client(const std::string &name, const std::string &cert) {
    rust_state_paths_t storage;
    const auto paths = get_persisted_paths(storage);
    std::lock_guard<std::mutex> state_lock(statefile::state_mutex());
    return rust_clients_add(paths, display_client_name_for_session(name, std::string {}, "Moonlight Client"s).c_str(), cert.c_str());
  }

  std::optional<named_cert_t> get_remembered_tls_client_identity(req_https_t request) {
    std::string json;
    if (!request || !request->grant || !rust_clients_resolve(request->grant, &json, rust_write_string)) {
      return std::nullopt;
    }
    return nlohmann::json::parse(json).get<named_cert_t>();
  }

#if defined(__linux__) && !defined(_WIN32)
  pending_peer_factory_t pending_peer(const req_https_t &request) {
    if (!get_remembered_tls_client_identity(request)) {
      return {};
    }
    return [request]() -> std::shared_ptr<pending_peer_t> {
      return std::make_shared<request_peer_t>(request);
    };
  }
#endif

  std::string get_client_uuid_from_request(req_https_t request, std::string *client_name_out = nullptr) {
    if (auto remembered = get_remembered_tls_client_identity(request)) {
      if (client_name_out) {
        *client_name_out = remembered->name;
      }
      return remembered->uuid;
    }
    return {};
  }

  named_cert_t resolve_client_identity_from_request(req_https_t request) {
    return get_remembered_tls_client_identity(request).value_or(named_cert_t {});
  }

  // Vibeshine grants stream viewing to every enabled paired client. Downstream
  // permission models must additionally require their current view|launch mask.
  hardware_metrics::access_t hardware_metrics_access(req_https_t request) {
    const auto settings = config::get_hardware_metrics_settings();
    return {settings.enabled, !resolve_client_identity_from_request(request).uuid.empty(), settings.interval_ms};
  }

  void write_hardware_metrics(resp_https_t response, const hardware_metrics::response_t &result) {
    http_server::headers_t headers;
    headers.emplace("Content-Type", "application/json");
    headers.emplace("Cache-Control", "no-store");
    response->write(result.status, result.body.dump(), headers);
  }

  void hardware_metrics_query(hardware_metrics::service_t &service, resp_https_t response, req_https_t request) {
    auto result = hardware_metrics::query(service, [&] {
      return hardware_metrics_access(request);
    },
                                          [&] {
                                            const auto identity = resolve_client_identity_from_request(request);
                                            return rtsp_stream::has_running_video_for_client(identity.uuid);
                                          });
    write_hardware_metrics(std::move(response), result);
  }

  std::mutex launch_request_mutex;
  std::mutex stream_lifecycle_gate;

  std::mutex &stream_lifecycle_mutex() {
    return stream_lifecycle_gate;
  }

#ifdef _WIN32
  void terminate_all_streams_from_host(const std::function<bool()> &authorized) {
    const bool drained = host_stream_control::terminate(authorized, [&] {
      std::lock_guard cancel_lock {launch_request_mutex};
      if (!authorized()) return;
      stream::session::cleanup_reservation_t cleanup_reservation;
      BOOST_LOG(info) << "Host end-stream shortcut: ending all streams and restoring the physical desktop.";
      // Existing natural reapers/closes/expiry notifications have drained.
      // Joins acquire lifecycle themselves; admission is closed without holding
      // lifecycle, so terminal-owned nested cleanup cannot deadlock on it.
      rtsp_stream::terminate_sessions(false);
      rust_process_terminate_app(false);
      remote_session::notify_monitor_shutdown();
      {
        // Old queued RTSP workers no longer own this epoch. Complete ordinary
        // runtime cleanup/config restoration before the final physical restore.
        std::unique_lock lifecycle_lock {stream_lifecycle_mutex()};
        (void) stream::session::finalize_shared_runtime_if_idle("host_end_stream", {.force_display_revert_when_idle = true});
        // A false finalizer result can mean either no armed work or retained
        // ownership after topology failure. Only the former is safe to finish.
        if (stream::session::has_shared_runtime_owner() ||
            !remote_display_topology::instance().shutdown_complete()) {
          BOOST_LOG(error) << "Host end-stream shortcut: runtime/display ownership remains; physical recovery deferred. Retry after the teardown or topology failure is resolved.";
          return;
        }
      }
      const auto cleanup = rust_display_terminate_all("end_stream_hotkey");
      if (!cleanup.virtual_displays_removed || !cleanup.physical_display_recovered) {
        BOOST_LOG(warning) << "Host end-stream shortcut: display recovery did not confirm an active physical monitor.";
      }
    });
    if (!drained) {
      BOOST_LOG(warning) << "Host end-stream shortcut: authorization changed or in-process activity did not drain within 30 seconds; physical recovery was not attempted.";
    }
  }
#endif

  std::unique_lock<std::mutex> acquire_stream_start_lifecycle_lock() {
    bool waited_for_teardown = false;
    for (;;) {
      std::unique_lock<std::mutex> lifecycle_lock {stream_lifecycle_gate};
      if (stream::session::teardown_sessions.load(std::memory_order_acquire) == 0) {
        if (waited_for_teardown) {
          BOOST_LOG(debug) << "Stream start: prior RTSP teardown completed; lifecycle gate acquired.";
        }
        return lifecycle_lock;
      }

      if (!waited_for_teardown) {
        waited_for_teardown = true;
        BOOST_LOG(debug) << "Stream start: yielding lifecycle gate to prior RTSP teardown.";
      }
      lifecycle_lock.unlock();
      std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
  }

  template<bool https>
  void print_req(req_https_t request) {
    BOOST_LOG(verbose) << "HTTP "sv << request->method << ' ' << request->path << " tunnel="sv << (https ? "HTTPS"sv : "NONE"sv);

    if (!request->header.empty()) {
      BOOST_LOG(verbose) << "Headers:"sv;
      for (auto &[name, val] : request->header) {
        BOOST_LOG(verbose) << name << " -- " << val;
      }
    }

    auto query = request->parse_query_string();
    if (!query.empty()) {
      BOOST_LOG(verbose) << "Query Params:"sv;
      for (auto &[name, val] : query) {
        BOOST_LOG(verbose) << name << " -- " << val;
      }
    }
  }

  template<bool https>
  void not_found(resp_https_t response, req_https_t request) {
    print_req<https>(request);

    pt::ptree tree;
    tree.put("root.<xmlattr>.status_code", 404);

    std::ostringstream data;

    pt::write_xml(data, tree);
    response->write(data.str());
    response->close_connection_after_response = true;
  }

  template<bool https>
  void serverinfo(resp_https_t response, req_https_t request) {
    print_req<https>(request);

    named_cert_t identity;
    bool metrics_supported = false;
    if constexpr (https) {
      identity = resolve_client_identity_from_request(request);
      metrics_supported = hardware_metrics::advertised(hardware_metrics_access(request));
    }
    const bool paired = !identity.uuid.empty();
    const auto local_endpoint = request->local_endpoint();

    nlohmann::json state {
      {"https", https},
      {"paired", paired},
      {"allow_clipboard", identity.allow_clipboard},
      {"allow_windows", identity.allow_windows && host_windows::supported()},
      {"allow_admin", identity.allow_admin},
      {"hostname", config::nvhttp.sunshine_name},
      {"ServerSoftware", PROJECT_NAME},
      {"ServerSoftwareVersion", PROJECT_VERSION},
      {"SloplightVersion", 1},
      {"uniqueid", http::unique_id},
      {"HttpsPort", net::map_port(PORT_HTTPS)},
      {"HardwareMetricsVersion", metrics_supported ? 1 : 0},
      {"SleepSupported", power_action::native_sleep_supported() ? 1 : 0},
      {"SleepAllowed", identity.allow_sleep ? 1 : 0},
      {"ExternalPort", net::map_port(PORT_HTTP)},
      // Moonlight clients track LAN IPv6 addresses separately from LocalIP which is expected to
      // always be an IPv4 address. If we return that same IPv6 address here, it will clobber the
      // stored LAN IPv4 address. To avoid this, we need to return an IPv4 address in this field
      // when we get a request over IPv6.
      //
      // HACK: We should return the IPv4 address of local interface here, but we don't currently
      // have that implemented. For now, we will emulate the behavior of GFE+GS-IPv6-Forwarder,
      // which returns 127.0.0.1 as LocalIP for IPv6 connections. Moonlight clients with IPv6
      // support know to ignore this bogus address.
      {"LocalIP", local_endpoint.address().is_v6() && !local_endpoint.address().to_v6().is_v4_mapped() ? "127.0.0.1" : net::addr_to_normalized_string(local_endpoint.address())},
      {"PyroWaveCriticalFecPercentage", config::stream.pyrowave_critical_fec_percentage},
    };
    // Optional Moonlight extension. These describe integration/configuration,
    // not proof that a particular game's limiter was successfully applied.
    // Virtual-display limiting is independent of the manual limiter switch.
    // Report the configured default display path; app/client overrides and
    // per-game provider success are resolved later at launch.
    const bool automatic_virtual_limiter =
      config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled &&
      config::frame_limiter.virtual_display_limiter_enabled();
#ifdef _WIN32
    state["FrameLimiterSupported"] = 1;
    state["FrameLimiterEnabled"] = automatic_virtual_limiter || (config::frame_limiter.enable &&
      !boost::iequals(config::frame_limiter.provider, "none") &&
      !boost::iequals(config::frame_limiter.provider, "disabled")) ? 1 : 0;
    state["VirtualDisplayFrameLimiterEnabled"] = config::frame_limiter.virtual_display_limiter_enabled() ? 1 : 0;
    state["FrameLimiterFpsLimitMilliHz"] = config::frame_limiter.fps_limit_millihz;
    // Artemis discovers virtual-display support from /serverinfo before launch.
    // Driver readiness remains a separate runtime state so it can offer recovery
    // when the Windows device is present but unavailable.
    state["VirtualDisplayCapable"] = true;
    state["VirtualDisplayDriverReady"] = VDISPLAY::vDisplayDriverStatus.load(std::memory_order_acquire) == VDISPLAY::DRIVER_STATUS::OK;
    state["VirtualDisplayHDRCapable"] = true;
#elif defined(__linux__)
    const bool limiter_provider_selected = platf::mangohud::linux_provider_selected(config::frame_limiter.provider);
    state["FrameLimiterSupported"] = 1;
    state["FrameLimiterEnabled"] = limiter_provider_selected && (config::frame_limiter.enable || automatic_virtual_limiter) ? 1 : 0;
    state["VirtualDisplayFrameLimiterEnabled"] = limiter_provider_selected && config::frame_limiter.virtual_display_limiter_enabled() ? 1 : 0;
    state["FrameLimiterFpsLimitMilliHz"] = config::frame_limiter.fps_limit_millihz;
    // Independent monitor support is separate from compositor HDR capture.
    const auto display_capabilities = rust_linux_display_get_capabilities();
    state["VirtualDisplayCapable"] = display_capabilities.independent_outputs;
    state["VirtualDisplayDriverReady"] = display_capabilities.independent_outputs_ready;
    state["VirtualDisplayHDRCapable"] = display_capabilities.independent_outputs_hdr;
#else
    (void) automatic_virtual_limiter;
    state["FrameLimiterSupported"] = 0;
    state["FrameLimiterEnabled"] = 0;
    state["VirtualDisplayFrameLimiterEnabled"] = 0;
    state["FrameLimiterFpsLimitMilliHz"] = 0;
    state["VirtualDisplayCapable"] = false;
    state["VirtualDisplayDriverReady"] = false;
    state["VirtualDisplayHDRCapable"] = false;
#endif

    // Only include the MAC address for requests sent from paired clients over HTTPS.
    // For HTTP requests, use a placeholder MAC address that Moonlight knows to ignore.
    if constexpr (https) {
      state["mac"] = platf::get_mac_address(net::addr_to_normalized_string(local_endpoint.address()));
    }

#ifdef _WIN32
    const auto advertised_video = advertised_encoder_capabilities_for_http();
#else
    const auto advertised_video = video::advertised_encoder_capabilities(true);
#endif
    state["hevc_mode"] = advertised_video.hevc_mode;
    state["av1_mode"] = advertised_video.av1_mode;
    // pyrowave_mode is 2 only when the probe passed and the pyrowave option is enabled.
    state["pyrowave_mode"] = advertised_video.pyrowave_mode;
    state["yuv444"] = {advertised_video.yuv444_for_codec[0], advertised_video.yuv444_for_codec[1], advertised_video.yuv444_for_codec[2]};

    // This is the host's outbound physical link, not measured end-to-end
    // throughput. Unknown, wireless, and virtual routes report zero.
#if defined(_WIN32) || defined(__linux__)
    if (paired && advertised_video.pyrowave_mode >= 2) {
      state["link_bps"] = platf::routed_link_bps(local_endpoint.address(), request->remote_endpoint().address());
    }
#endif

    state["client"] = identity.uuid;
    state["confirm_app_replacement"] = config::video.remote_monitor_confirm_app_replacement;

    rust_nvhttp_serverinfo(request->get_handle(), state.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace).c_str());
  }

  nlohmann::json get_all_clients() {
    nlohmann::json named_cert_nodes = nlohmann::json::array();
#ifdef _WIN32
    // A temporary control handle queries capability without changing driver state.
    const bool catalog_supported = VDISPLAY::supportsRequestedResolutionCatalog();
#endif
    std::list<std::string> connected_uuids = rtsp_stream::get_all_session_client_uuids();
    for (const auto &named_cert : get_clients()) {
      nlohmann::json named_cert_node;
      named_cert_node["name"] = named_cert.name;
      named_cert_node["uuid"] = named_cert.uuid;
      named_cert_node["enabled"] = named_cert.enabled;
      named_cert_node["allow_sleep"] = named_cert.allow_sleep;
      named_cert_node["allow_clipboard"] = named_cert.allow_clipboard;
      named_cert_node["allow_windows"] = named_cert.allow_windows;
      named_cert_node["allow_admin"] = named_cert.allow_admin;
      named_cert_node["hdr_profile"] = named_cert.hdr_profile;
      named_cert_node["display_mode"] = named_cert.display_mode;
      named_cert_node["output_name_override"] = named_cert.output_name_override;
      named_cert_node["virtual_display_mode"] = named_cert.virtual_display_mode;
      named_cert_node["virtual_display_layout"] = named_cert.virtual_display_layout;
      named_cert_node["always_use_virtual_display"] = named_cert.always_use_virtual_display;
      named_cert_node["requested_resolution_only"] = named_cert.requested_resolution_only;
#ifdef _WIN32
      named_cert_node["requested_resolution_catalog_supported"] = catalog_supported;
#endif
      named_cert_node["prefer_10bit_sdr"] = named_cert.prefer_10bit_sdr;
      if (named_cert.last_seen) {
        named_cert_node["last_seen"] = named_cert.last_seen;
      }
      if (!named_cert.config_overrides.empty()) {
        nlohmann::json overrides = nlohmann::json::object();
        for (const auto &[k, v] : named_cert.config_overrides) {
          if (k.empty()) {
            continue;
          }
          try {
            overrides[k] = nlohmann::json::parse(v);
          } catch (...) {
            overrides[k] = v;
          }
        }
        named_cert_node["config_overrides"] = std::move(overrides);
      }

      bool connected = false;
      if (!connected_uuids.empty()) {
        for (auto it = connected_uuids.begin(); it != connected_uuids.end(); ++it) {
          if (*it == named_cert.uuid) {
            connected = true;
            connected_uuids.erase(it);
            break;
          }
        }
      }
      named_cert_node["connected"] = connected;
      named_cert_nodes.push_back(named_cert_node);
    }

    return named_cert_nodes;
  }

  nlohmann::json get_remote_display_layout() {
    return remote_display_topology::normalize_layout(get_layout());
  }

  bool set_remote_display_layout(const nlohmann::json &layout, std::string &error) {
    std::lock_guard layout_lock(display_layout_mutex);
    const auto physical_ids = remote_display_topology::instance().physical_node_ids();
    std::vector<std::string> known_clients;
    for (const auto &client : get_clients()) known_clients.push_back(client.uuid);
    if (!remote_display_topology::validate_layout(layout, known_clients, physical_ids, error)) return false;
    const auto canonical_layout = remote_display_topology::normalize_layout(layout);
    rust_clients_set_layout(canonical_layout.dump().c_str());
    save_state();
    remote_display_topology::instance().set_layout(canonical_layout);
    return true;
  }

  void mark_client_last_seen(const std::string &uuid) {
    if (!uuid.empty() && rust_clients_update(uuid.c_str(), nlohmann::json {{"last_seen", now_seconds()}}.dump().c_str())) {
      save_state();
    }
  }

  void applist(resp_https_t response, req_https_t request) {
    print_req<true>(request);

#ifdef _WIN32
    const auto advertised_video = advertised_encoder_capabilities_for_http();
#else
    const auto advertised_video = video::advertised_encoder_capabilities(true);
#endif

    const nlohmann::json state {
      {"hdr", advertised_video.hevc_mode == 3 || advertised_video.av1_mode == 3},
      {"client", resolve_client_identity_from_request(request).uuid},
    };
    rust_nvhttp_applist(request->get_handle(), state.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace).c_str());
  }

  void cancel(resp_https_t response, req_https_t request) {
    print_req<true>(request);

#ifdef _WIN32
    // Reserve cleanup before sampling process/session state and retain it
    // through session teardown, app termination, and final display cleanup.
    stream::session::cleanup_reservation_t cleanup_reservation;
#endif

    reply_t tree;
    auto g = util::fail_guard([&]() {
      tree.send(request);
    });

    const auto identity = resolve_client_identity_from_request(request);
    if (identity.uuid.empty()) {
      tree.put("root.cancel", 0);
      tree.put("root.<xmlattr>.status_code", 403);
      tree.put("root.<xmlattr>.status_message", "A paired TLS client identity is required");
      return;
    }

    host_stream_control::activity_guard_t activity;
    if (!activity) {
      tree.put("root.cancel", 0);
      tree.put("root.<xmlattr>.status_code", 503);
      tree.put("root.<xmlattr>.status_message", "Host end-stream cleanup is in progress. Retry after it completes.");
      return;
    }

    const bool has_running_app = rust_process_poll_app() > 0;
    if (!has_running_app) {
      // Natural app exit clears its owner before the client sends the final
      // cancel request. Acknowledge the completed operation without touching
      // another client's transports or a concurrently admitted application.
      tree.put("root.cancel", 1);
      tree.put("root.<xmlattr>.status_code", 200);
      return;
    }
    std::string active_client;
    std::uint64_t active_vdd_token;
    rust_process_get_active_game(&active_vdd_token, &active_client, rust_write_string);
    if (rust_remote_has_owners() && identity.uuid != active_client) {
      tree.put("root.cancel", 0);
      tree.put("root.<xmlattr>.status_code", 403);
      tree.put("root.<xmlattr>.status_message", "Only the configured running-game owner may cancel this game while Remote Input or Remote Monitor is active");
      return;
    }
    rust_remote_clear_confirmation(true, identity.uuid.c_str());

    tree.put("root.cancel", 1);
    tree.put("root.<xmlattr>.status_code", 200);

#ifdef _WIN32
    const bool preserve_deferred_launch =
      has_running_app &&
      rust_process_is_launch_deferred() &&
      rtsp_stream::session_count_no_cleanup() == 0;
    if (preserve_deferred_launch) {
      BOOST_LOG(info) << "Cancel requested while app launch is deferred; preserving deferred app and virtual display state.";
    }
#else
    constexpr bool preserve_deferred_launch = false;
#endif
    rtsp_stream::terminate_sessions(preserve_deferred_launch);

    if (has_running_app && !preserve_deferred_launch) {
      rust_process_terminate_app(get_arg(request->parse_query_string(), "keep_app", "0") == "1"sv);
    }
    // The config needs to be reverted regardless of whether the app was terminated or not.

#ifdef _WIN32
    if (!preserve_deferred_launch) {
      // RTSP session termination above is synchronous, so by the time we reach
      // this point the old session threads have already completed their joins.
      cleanup_virtual_display_if_idle();
    }
#endif
  }

  void appasset(resp_https_t response, req_https_t request) {
    print_req<true>(request);

    auto args = request->parse_query_string();
    const auto appid = get_arg(args, "appid", "0");
    rust_nvhttp_appasset(request->get_handle(), appid.c_str(), util::from_view(appid), get_arg(args, "appuuid", "").c_str(), rust_process_poll_app());
  }

  namespace {
    constexpr std::size_t clipboard_formats_max_bytes = 32U * 1024U * 1024U;

    // Set while the servers run
    std::function<bool(std::string_view operation, std::function<void(bool canceled)> task)> submit_mutation;

    std::string format_handle(std::uint64_t handle) {
      return std::format("0x{:x}", handle);
    }

    nlohmann::json get_desk_json(const app_desk::desk_t &desk) {
      return {
        {"display", desk.display},
        {"capture", desk.capture},
        {"capture_size", desk.capture_size},
        {"rect", desk.rect},
        {"fps", desk.fps},
        {"dpi", desk.dpi},
      };
    }

    nlohmann::json get_desk_layout(const std::string &client) {
      const auto layout = app_desk::layout(client);
      // When the snapshot became true, on the frames' clock: after the atlas took its slots
      nlohmann::json out {
        {"valid", layout.valid},
        {"etag", layout.etag},
        {"moved", layout.moved},
        {"ts", stream::video_clock_now()},
        {"windows", nlohmann::json::array()},
        {"cursor", layout.cursor},
        {"atlas_us", layout.atlas_us},
        {"seq", layout.seq},
        {"pointer_lock", layout.pointer_lock ? format_handle(layout.pointer_lock) : std::string()},
        {"hard_repacks", layout.hard_repacks},
        {"ghosts", layout.ghosts},
      };
      if (layout.moved) {
        const auto desk = app_desk::get(client);
        out["fps"] = desk && desk->fps > 0 ? desk->fps : 60;
      }
  #ifdef _WIN32
      // Diagnostics: cells kept at earlier pixels (windows not as laid out yet, background
      // windows at a lower frame rate)
      const auto h = desk_hold::stats();
      out["hold"] = {{"frames", h.frames}, {"matched", h.matched}, {"known", h.known}, {"held", h.held}, {"refreshed", h.refreshed}, {"unlike", h.unlike}, {"unnumbered", h.unnumbered}, {"rect", {h.x, h.y, h.w, h.h}}, {"fps", h.fps}, {"regions", h.regions}, {"seq", h.seq}};
  #endif
      for (const auto &w : layout.windows) {
        out["windows"].push_back({
          {"hwnd", format_handle(w.handle)},
          {"owner", format_handle(w.owner)},
          {"pid", w.pid},
          {"process", w.process},
          {"title", w.title},
          {"kind", w.kind},
          {"rect", w.rect},
          {"state", w.state},
          {"focused", w.focused},
          {"caption", w.caption},
          {"radius", w.radius},
          {"min", w.min_size},
          {"max", w.max_size},
          {"resizable", w.resizable},
          {"step", w.resize_step},
          {"step_base", w.resize_base},
          {"z", w.z},
          {"icon", w.icon_key},
          {"slot", w.slot},
          {"alpha_slot", w.alpha_slot},
          {"alpha_scale", w.alpha_scale},
          {"alpha_strips", w.alpha_strips},
          {"stable", w.stable},
          {"scale", w.scale},
          {"pieces", w.pieces},
        });
      }
      return out;
    }

    nlohmann::json call_desk(const std::string &input) {
      const auto args = nlohmann::json::parse(input);
      const auto call = args.at("call").get<std::string>();
      const auto client = args.value("client", std::string {});
      const auto handle = args.value("hwnd", std::uint64_t {0});
      const auto number = [&](const char *name) {
        return args.value(name, 0);
      };
      const auto with_error = [](bool ok, const std::string &error) {
        nlohmann::json out {{"status", ok}};
        if (!ok) {
          out["error"] = error;
        }
        return out;
      };
      if (call == "list_windows") {
        if (args.at("all").get<bool>()) {
          return {{"all", host_windows::list_all()}};
        }
        nlohmann::json windows = nlohmann::json::array();
        for (const auto &w : host_windows::list()) {
          windows.push_back({
            {"hwnd", format_handle(w.handle)},
            {"title", w.title},
            {"process", w.process},
            {"pid", w.pid},
            {"rect", w.rect},
            {"bounds", w.bounds},
            {"client", w.client},
            {"caption", w.caption},
            {"borders", w.borders},
            {"state", w.state},
            {"focused", w.focused},
            {"icon", w.icon_key},
            {"monitor", w.monitor},
            {"monitor_rect", w.monitor_rect},
            {"dpi", w.dpi},
          });
        }
        return {{"windows", windows}};
      }
      if (call == "hit_test_window") {
        return host_windows::exists(handle) ? nlohmann::json(host_windows::hit_test_point(handle, number("x"), number("y"))) : nlohmann::json();
      }
      if (call == "describe_window") {
        return app_desk::describe_window(args.value("foreground", false) ? app_desk::foreground_window() : handle);
      }
      if (call == "act_on_window") {
        host_windows::op_e op;
        if (!host_windows::parse_op(args.at("op").get<std::string>(), op)) {
          return nullptr;
        }
        return host_windows::action(handle, op, number("x"), number("y"), number("w"), number("h"));
      }
      if (call == "desk_adopt") {
        return app_desk::adopt(client, handle, number("x"), number("y"), number("w"), number("h"));
      }
      if (call == "desk_release") {
        return app_desk::release(client, handle);
      }
      if (call == "desk_park") {
        return app_desk::park(client, handle);
      }
      if (call == "desk_resize") {
        return app_desk::resize(client, handle, number("w"), number("h"));
      }
      if (call == "open_desk") {
        const auto &options = args.at("options");
        app_desk::options_t desk_options;
        desk_options.unfocused_divisor = options.at("unfocused_divisor");
        desk_options.skip_covered = options.at("skip_covered");
        desk_options.atlas_w = options.at("atlas_w");
        desk_options.atlas_h = options.at("atlas_h");
        desk_options.background_qp = options.at("background_qp");
        desk_options.efficient = options.at("efficient");
        desk_options.quiet_idle = options.at("quiet_idle");
        desk_options.direct = options.at("direct");
        const auto desk = app_desk::open(client, number("w"), number("h"), number("fps"), number("dpi"), desk_options);
        return desk.valid ? get_desk_json(desk) : nlohmann::json();
      }
      if (call == "resize_desk_streams") {
        return stream::resize_desk_sessions(client, number("w"), number("h"));
      }
      if (call == "close_desk") {
        app_desk::close(client);
        return nullptr;
      }
      if (call == "order_desk") {
        return app_desk::order(client, args.at("hwnds").get<std::vector<std::uint64_t>>(), args.at("focus").get<bool>());
      }
      if (call == "pin_desk") {
        return app_desk::pin(client, args.at("front").get<std::vector<std::uint64_t>>(), args.at("back").get<std::vector<std::uint64_t>>());
      }
      if (call == "get_desk") {
        const auto desk = app_desk::get(client);
        return desk ? get_desk_json(*desk) : nlohmann::json();
      }
      if (call == "get_desk_layout") {
        return get_desk_layout(client);
      }
      if (call == "list_launchables") {
        const auto list = app_launcher::list(args.at("refresh").get<bool>());
        nlohmann::json out = {{"status", list.ok}, {"apps", nlohmann::json::array()}, {"commands", nlohmann::json::array()}};
        for (const auto &a : list.apps) {
          out["apps"].push_back({{"name", a.name}, {"id", a.id}, {"icon", a.icon_key}});
        }
        for (const auto &c : list.commands) {
          out["commands"].push_back({{"name", c.name}, {"path", c.path}});
        }
        return out;
      }
      if (call == "launch") {
        const auto id = args.at("id").get<std::string>();
        std::string error;
        const bool ok = !id.empty() ? app_launcher::launch_app(id, error) : app_launcher::launch_command(args.at("command").get<std::string>(), error);
        return with_error(ok, error);
      }
      if (call == "set_keyboard_language") {
        std::string error;
        const bool ok = keyboard_language::set(args.at("lang").get<std::string>(), error);
        return with_error(ok, error);
      }
      throw std::invalid_argument("Unknown desk call " + call);
    }

    std::string_view to_view(rust_str_t text) {
      return {text.data, text.length};
    }

    std::unordered_map<std::string, std::string> to_overrides(rust_str_t json) {
      return nlohmann::json::parse(to_view(json)).get<std::unordered_map<std::string, std::string>>();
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
      session->gen1_framegen_fix = raw.gen1_framegen_fix;
      session->gen2_framegen_fix = raw.gen2_framegen_fix;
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
        confighttp::pass_string(context, write, item);
      }
    }

    const rust_launch_platform_t launch_platform {
      .prepare_app_launch = [](const rust_launch_session_t *session, rust_str_t request, void *context, rust_write_bytes_t write) {
        auto launch = nlohmann::json::parse(to_view(request));
        const auto launch_session = to_launch_session(*session);
        nlohmann::json result {{"status", 0}};
#ifdef _WIN32
        if (launch.at("lossless_warmup").get<bool>()) {
          platf::frame_limiter_prepare_launch(rtsp_stream::make_framegen_stream_start_policy(
            *launch_session,
            launch_session->lossless_scaling_rtss_limit.value_or(0) > 0 ? launch_session->lossless_scaling_rtss_limit : std::nullopt,
            config::video.capture,
            platf::dxgi::should_use_wgc_default(),
            config::frame_limiter.virtual_display_limiter_enabled(),
            config::frame_limiter.fixed_virtual_display_refresh_multiplier(),
            config::frame_limiter.fixed_virtual_display_refresh_millihz(launch_session->client_vrr_requested)
          ));
        }
#elif defined(__linux__)
        result = platf::prepare_app_environment(*launch_session, launch.at("app"), launch.at("env"));
#endif
        confighttp::pass_string(context, write, result.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace));
      },
      .get_config = [](void *context, rust_write_bytes_t write) {
        nlohmann::json json {
          {"sunshine_name", config::nvhttp.sunshine_name},
          {"output_name", config::video.output_name},
          {"virtual_display_mode", static_cast<int>(config::video.virtual_display_mode)},
          {"virtual_display_layout", static_cast<int>(config::video.virtual_display_layout)},
          {"configuration_option", static_cast<int>(config::video.dd.configuration_option)},
          {"hdr_request_override", static_cast<int>(config::video.dd.hdr_request_override)},
          {"virtual_display_scale_percent", config::video.dd.virtual_display_scale_percent},
          {"config_revert_on_disconnect", config::video.dd.config_revert_on_disconnect},
          {"terminate_on_first_request", config::video.remote_monitor_terminate_on_first_request},
          {"confirm_app_replacement", config::video.remote_monitor_confirm_app_replacement},
          {"refresh_multiplier", config::frame_limiter.fixed_virtual_display_refresh_multiplier()},
          {"fixed_refresh_millihz", config::frame_limiter.fixed_virtual_display_refresh_millihz(false)},
          {"vrr_fixed_refresh_millihz", config::frame_limiter.fixed_virtual_display_refresh_millihz(true)},
          {"rtx_hdr", rtsp_stream::rtx_hdr_enabled(config::video)},
        };
#ifdef _WIN32
        static const auto windows_build = platf::query_windows_version().build_number;
        if (windows_build) json["windows_build"] = *windows_build;
#endif
        confighttp::pass_string(context, write, json.dump());
      },
      .merge_overrides = [](rust_str_t layers, void *context, rust_write_bytes_t write) {
        std::unordered_map<std::string, std::string> merged;
        for (const auto &layer : nlohmann::json::parse(to_view(layers))) {
          config::merge_config_overrides(merged, layer.get<std::unordered_map<std::string, std::string>>());
        }
        confighttp::pass_string(context, write, nlohmann::json(merged).dump());
      },
      .are_overrides_compatible = [](rust_str_t overrides) {
        return config::adapter_config_overrides_compatible_with_active(to_overrides(overrides));
      },
      .get_runtime_overrides = [](void *context, rust_write_bytes_t write) {
        confighttp::pass_string(context, write, nlohmann::json(config::runtime_config_overrides_snapshot()).dump());
      },
      .set_runtime_overrides = [](rust_str_t overrides) {
        config::set_runtime_config_overrides(to_overrides(overrides));
      },
      .apply_config = [](void *context, void (*capture)(void *context)) {
        config::apply_config_now(context ? config::display_transition::before_mutation_f {[context, capture] {
          capture(context);
        }} : config::display_transition::before_mutation_f {});
      },
      .mark_deferred_reload = config::mark_deferred_reload,
      .enter_apply_gate = []() -> void * {
        return new auto(config::acquire_apply_read_gate());
      },
      .leave_apply_gate = [](void *gate) {
        delete static_cast<std::shared_lock<std::shared_mutex> *>(gate);
      },
      .record_active_adapter_config = config::record_active_adapter_config,
      .set_output_override = [](const char *output) {
        config::set_runtime_output_name_override(output ? std::optional<std::string> {output} : std::nullopt);
      },
      .get_output_override = [](void *context, rust_write_bytes_t write) {
        const auto output = config::runtime_output_name_override();
        if (output) confighttp::pass_string(context, write, *output);
        return output.has_value();
      },
      .get_active_output = [](void *context, rust_write_bytes_t write) {
        confighttp::pass_string(context, write, config::get_active_output_name());
      },
      .get_guide_button = [](rust_str_t app_overrides, rust_str_t client_overrides, int *key, int *controller) {
        const auto button = config::guide_button_config_for_session(to_overrides(app_overrides), to_overrides(client_overrides));
        *key = button.key;
        *controller = button.controller;
      },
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
      .activate_monitor = [](rust_str_t client, rust_str_t label, rust_str_t mode, bool hdr, std::uint64_t generation, rust_launch_monitor_state_t *state, void *context, rust_write_bytes_t write) {
        const auto monitor = remote_session::activate_or_resume_monitor(to_view(client), to_view(label), to_view(mode), hdr, generation);
        *state = {monitor.accepted, monitor.ready, monitor.retryable, monitor.hdr_enabled};
        confighttp::pass_string(context, write, monitor.output);
        confighttp::pass_string(context, write, monitor.error);
      },
      .release_monitor = [](rust_str_t client, std::uint64_t generation, rust_str_t reason) {
        return remote_session::release_monitor(to_view(client), generation, to_view(reason));
      },
      .cleanup_idle_display = [] {
#if defined(_WIN32) || defined(__linux__)
        cleanup_virtual_display_if_idle_locked();
#endif
      },
      .enter_activity = []() -> void * {
        auto activity = std::make_unique<host_stream_control::activity_guard_t>();
        return *activity ? activity.release() : nullptr;
      },
      .leave_activity = [](void *activity) {
        delete static_cast<host_stream_control::activity_guard_t *>(activity);
      },
      .get_encryption_mode = [](rust_str_t address) {
        return net::encryption_mode_for_address(boost::asio::ip::make_address(to_view(address)));
      },
      .get_rtsp_address = [](rust_str_t local, void *context, rust_write_bytes_t write) {
        confighttp::pass_string(context, write, std::format("{}:{}", net::addr_to_url_escaped_string(boost::asio::ip::make_address(to_view(local))), static_cast<int>(net::map_port(rtsp_stream::RTSP_SETUP_PORT))));
      },
      .get_capture_outputs = [](void *context, rust_write_bytes_t write) {
        pass_list(platf::display_names(), context, write);
      },
      .probe_encoders = [] {
        return video::probe_encoders() != 0;
      },
      .has_successful_encoder_probe = video::has_successful_encoder_probe,
      .is_virtual_display_ready = [] {
#ifdef _WIN32
        return VDISPLAY::vDisplayDriverStatus.load(std::memory_order_acquire) == VDISPLAY::DRIVER_STATUS::OK;
#else
        return false;
#endif
      },
      .reserve_identity = [](rust_str_t client, rust_str_t name, int width, int height, int fps, bool hdr, rust_launch_reservation_t *reservation) {
        const auto reserved = remote_display_topology::instance().reserve_normal_game_identity(std::string {to_view(client)}, std::string {to_view(name)}, {.width = width, .height = height, .refresh_hz = fps, .hdr = hdr});
        *reservation = {reserved.accepted, reserved.newly_reserved, reserved.token};
      },
      .rollback_identity = [](rust_str_t client, std::uint64_t token) {
        return remote_display_topology::instance().rollback_normal_game_identity(std::string {to_view(client)}, token);
      },
      .get_topology_clients = [](bool managed, void *context, rust_write_bytes_t write) {
        const auto &topology = remote_display_topology::instance();
        pass_list(managed ? topology.managed_client_identity_ids() : topology.protected_remote_monitor_client_ids(), context, write);
      },
      .reapply_topology = [] {
        return remote_display_topology::instance().reapply_composed_topology();
      },
      .is_generic_cleanup_allowed = [] {
        return remote_display_topology::instance().generic_virtual_display_cleanup_allowed();
      },
      .refresh_monitor_baseline = [](bool extend_active_stream) {
#if defined(_WIN32) || defined(__linux__)
        refresh_remote_monitor_baseline(extend_active_stream);
#endif
      },
#ifdef _WIN32
      .windows = {
        .reserve_cleanup = []() -> void * {
          return new stream::session::cleanup_reservation_t;
        },
        .release_cleanup = [](void *reservation) {
          delete static_cast<stream::session::cleanup_reservation_t *>(reservation);
        },
        .cancel_paused_display_cleanup = stream::cancel_paused_display_cleanup,
        .get_active_display_name = [](rust_str_t device_id, void *context, rust_write_bytes_t write) {
          const auto name = display_device::active_display_name_for_device_id(std::string {to_view(device_id)});
          if (name) confighttp::pass_string(context, write, *name);
          return name.has_value();
        },
        .get_output_state = [](rust_str_t output) {
          return static_cast<std::uint8_t>(display_device::get_output_state(std::string {to_view(output)}));
        },
        .get_refresh_rates = [](void *context, rust_write_bytes_t write) {
          const auto devices = display_helper_integration::enumerate_devices();
          if (!devices) return;
          std::map<std::string, std::pair<unsigned int, unsigned int>> rates;
          for (const auto &device : *devices) {
            if (device.m_device_id.empty() || !device.m_info || VDISPLAY::is_virtual_display_output(device.m_device_id)) continue;
            if (const auto *rational = std::get_if<display_device::Rational>(&device.m_info->m_refresh_rate)) {
              rates[device.m_device_id] = {rational->m_numerator, rational->m_denominator};
            } else if (const auto *value = std::get_if<double>(&device.m_info->m_refresh_rate)) {
              rates[device.m_device_id] = {static_cast<unsigned int>(std::round(*value * 1000)), 1000u};
            }
          }
          if (!rates.empty()) confighttp::pass_string(context, write, nlohmann::json(rates).dump());
        },
        .is_helper_session_available = display_helper_session_available,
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
        .get_shared_guid = [](void *context, rust_write_bytes_t write) {
          confighttp::pass_string(context, write, http::shared_virtual_display_guid_snapshot());
        },
        .set_shared_guid = [](rust_str_t guid) {
          http::set_shared_virtual_display_guid(std::string {to_view(guid)});
          save_state();
        },
        .does_render_adapter_match = [](const std::uint8_t *guid, rust_str_t context) {
          GUID display_guid;
          std::memcpy(&display_guid, guid, sizeof(display_guid));
          return VDISPLAY::configuredRenderAdapterMatchesVirtualDisplay(display_guid, to_view(context));
        },
        .should_auto_enable_virtual_display = VDISPLAY::should_auto_enable_virtual_display,
        .set_client_scale_percent = VDISPLAY::set_client_scale_percent,
        .set_output_override_lease = [](const char *output) {
          return config::set_runtime_output_name_override_with_lease(output);
        },
        .clear_output_override_lease = [](std::uint64_t lease) {
          (void) config::clear_runtime_output_name_override_if_lease(lease);
        },
        .request_capture_reinit = [] {
          if (mail::man) mail::man->event<int>(mail::switch_display)->raise(-1);
        },
      },
#endif
    };

    const rust_nvhttp_platform_t rust_platform {
      .run_mutation = [](rust_str_t operation, void *task, void (*run)(void *task, bool canceled)) {
        return submit_mutation && submit_mutation({operation.data, operation.length}, [task, run](bool canceled) {
                 run(task, canceled);
               });
      },
      .run_idle = [](bool probe, void *context, void (*run)(void *context)) {
        if (probe) {
          auto lifecycle_lock = acquire_stream_start_lifecycle_lock();
          if (has_stream_session_activity()) {
            return false;
          }
          run(context);
          return true;
        }
        std::unique_lock gate(stream_lifecycle_gate, std::try_to_lock);
        if (!gate.owns_lock()) {
          return false;
        }
        // An app retained for Resume counts; its liveness isn't polled while the gate is held
        const bool activity[] {
          rust_process_get_app_id() > 0,
          rtsp_stream::has_pending_launch_or_startup(),
          rtsp_stream::session_count_no_cleanup() > 0,
          stream::session::running_sessions.load(std::memory_order_acquire) != 0,
          stream::session::teardown_sessions.load(std::memory_order_acquire) != 0,
          has_remote_role_owner(),
        };
        if (std::ranges::any_of(activity, std::identity {})) {
          return false;
        }
        run(context);
        return true;
      },
      .add_client = [](rust_str_t name, rust_str_t cert) {
        return add_authorized_client({name.data, name.length}, {cert.data, cert.length});
      },
#if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
      .require_pin = system_tray::update_tray_require_pin,
#else
      .require_pin = nullptr,
#endif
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
        confighttp::pass_string(context, write, formats ? platf::get_clipboard_formats(clipboard_formats_max_bytes) : platf::get_clipboard());
      },
      .get_clipboard_sequence = platf::get_clipboard_sequence,
      .set_clipboard = [](bool formats, rust_str_t content) {
        return formats ? platf::set_clipboard_formats({content.data, content.length}) : platf::set_clipboard({content.data, content.length});
      },
      .windows_supported = host_windows::supported,
      .get_window_icon = [](std::uint64_t handle, void *context, rust_write_bytes_t write) {
        confighttp::pass_string(context, write, host_windows::icon_png(handle));
      },
      .get_launchable_icon = [](rust_str_t key, void *context, rust_write_bytes_t write) {
        const auto png = app_launcher::icon_png({key.data, key.length});
        if (png) {
          confighttp::pass_string(context, write, *png);
        }
        return png.has_value();
      },
      .desk = confighttp::run<call_desk>,
    };
  }  // namespace

  void init_process() {
    static platf::steam::lifecycle::tracker game_tracker;
    static platf::steam::lifecycle::tracker launcher_tracker;
    static std::unique_ptr<managed_app_focus::session> focus;
    static constexpr auto to_string = [](rust_str_t value) {
      return std::string {value.data, value.length};
    };
    static constexpr auto to_paths = [](const rust_str_t *dirs, std::size_t count) {
      std::vector<std::filesystem::path> paths;
      for (std::size_t i = 0; i < count; ++i) paths.emplace_back(to_string(dirs[i]));
      return paths;
    };
    static constexpr auto get_tracker = [](bool launcher) -> platf::steam::lifecycle::tracker & {
      return launcher ? launcher_tracker : game_tracker;
    };
    struct refresh_gates_t {
      std::unique_lock<std::mutex> lifecycle;
      std::shared_lock<std::shared_mutex> configuration;
      std::unique_lock<std::recursive_mutex> apps_file;
    };
    static const rust_process_platform_t platform {
      .begin_tracking = [](bool launcher, const rust_str_t *dirs, std::size_t count, bool adopt_existing) {
        return get_tracker(launcher).begin(to_paths(dirs, count), {.adopt_existing = adopt_existing});
      },
      .finish_tracking = [](bool launcher, void *context, rust_write_bytes_t write) {
        auto &tracker = get_tracker(launcher);
        const auto result = tracker.finish();
        for (const auto &[pid, _] : tracker.tree().processes) {
          const auto id = static_cast<std::uint32_t>(pid);
          write(context, reinterpret_cast<const std::uint8_t *>(&id), sizeof(id));
        }
        return result.associated() ? 0 : result.reason.find("unavailable") == std::string::npos ? 1 : 2;
      },
      .tracked_alive = [](bool launcher) {
        return get_tracker(launcher).retained_processes_alive();
      },
      .clear_tracking = [](bool launcher) {
        get_tracker(launcher).clear();
      },
      .stop_tracked = [](std::uint64_t grace_ms, rust_process_stop_t *result) {
        if (game_tracker.tree().empty()) {
          return false;
        }
        const auto stopped = platf::steam::lifecycle::stop_tree(
          game_tracker.tree(),
          *platf::steam::lifecycle::native_process_controller(),
          {.grace_period = std::chrono::milliseconds(grace_ms)}
        );
        *result = {stopped.terminate_sent, stopped.kill_sent, stopped.skipped, stopped.complete};
        return true;
      },
      .path_is_within = [](rust_str_t path, rust_str_t directory) {
        return platf::steam::lifecycle::path_is_within(to_string(path), to_string(directory));
      },
      .shows_windows = []([[maybe_unused]] rust_str_t directory) {
#ifdef _WIN32
        return !platf::focus::discover_game_windows(std::filesystem::path(to_string(directory)).wstring()).empty();
#else
        return false;
#endif
      },
      .start_focus = [](rust_str_t kind, rust_str_t id, const rust_str_t *dirs, std::size_t count) {
        focus = managed_app_focus::start({to_string(kind), to_string(id), to_paths(dirs, count)}, managed_app_focus::settings);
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
      .enter_start = []() -> void * {
        auto admission = std::make_unique<host_stream_control::start_guard_t>(host_stream_control::request_ticket());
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
      // A configuration callback can already own the lifecycle mutex or the configuration write
      // gate on this thread, and deleteApp can own the apps file while it waits for the write gate
      .enter_refresh = []() -> void * {
        if (config::is_applying_on_this_thread()) return nullptr;
        std::unique_lock lifecycle {stream_lifecycle_mutex(), std::try_to_lock};
        if (!lifecycle) return nullptr;
        std::shared_lock configuration {config::apply_gate_mutex(), std::try_to_lock};
        if (!configuration) return nullptr;
        std::unique_lock apps_file {confighttp::apps_file_mutex(), std::try_to_lock};
        if (!apps_file) return nullptr;
        return new refresh_gates_t {std::move(lifecycle), std::move(configuration), std::move(apps_file)};
      },
      .leave_refresh = [](void *gates) {
        delete static_cast<refresh_gates_t *>(gates);
      },
      .load_apps = [] {
        statefile::migrate_recent_state_keys();
        std::lock_guard lock {statefile::state_mutex()};
        const auto paths = statefile::paths();
        return rust_apps_load(&paths);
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
      .release_game_identity = []([[maybe_unused]] rust_str_t client, [[maybe_unused]] std::uint64_t token) {
#if defined(_WIN32) || defined(__linux__)
        remote_display_topology::instance().release_normal_game_identity(to_string(client), token);
#endif
      },
      .show_stopped = []([[maybe_unused]] rust_str_t name) {
#if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
        system_tray::update_tray_stopped(to_string(name));
#endif
      },
      .restore_config = [](bool apply_now) {
        config::clear_runtime_config_overrides();
        if (apply_now) {
          config::apply_config_now();
        } else {
          config::mark_deferred_reload();
        }
      },
      .stop_frame_limiter = [] {
#ifdef __linux__
        platf::frame_limiter_streaming_stop(platf::frame_limiter_owner::application);
#endif
      },
      .remove_limiter_state = []([[maybe_unused]] rust_str_t steam_id) {
#ifdef __linux__
        platf::mangohud::remove_state(to_string(steam_id));
#endif
      },
      .set_application_active = []([[maybe_unused]] bool active) {
#ifdef _WIN32
        platf::dualsense_usbip_gamepad::set_application_active(active);
#endif
      },
      .get_session_count = rtsp_stream::session_count_no_cleanup,
      .prepare_deferred_launch = []([[maybe_unused]] rust_str_t request, [[maybe_unused]] int rtss_limit) {
#ifdef _WIN32
        const auto app = nlohmann::json::parse(to_view(request));
        const std::optional<int> rtss_warmup_limit = rtss_limit > 0 ? std::make_optional(rtss_limit) : std::nullopt;
        const bool frame_generation_enabled = app.at("frame_generation_enabled").get<bool>();
        const bool gen1_framegen_fix = app.at("gen1_framegen_fix").get<bool>();
        const bool gen2_framegen_fix = app.at("gen2_framegen_fix").get<bool>();
        const bool wants_frame_limit = config::frame_limiter.enable ||
                                       frame_generation_enabled ||
                                       gen1_framegen_fix ||
                                       gen2_framegen_fix ||
                                       rtss_warmup_limit;
        if (!wants_frame_limit) {
          return false;
        }
        bool warmup_uses_virtual =
          app.at("virtual_screen").get<bool>() ||
          config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled;
        if (const auto &mode = app.at("virtual_display_mode_override"); !mode.is_null()) {
          warmup_uses_virtual = static_cast<config::video_t::virtual_display_mode_e>(mode.get<int>()) != config::video_t::virtual_display_mode_e::disabled;
        }
        if (const auto &output = app.at("output_name_override"); !output.is_null() && !output.get<std::string>().empty() && !VDISPLAY::is_virtual_display_selection(output.get<std::string>())) {
          warmup_uses_virtual = false;
        }
        platf::frame_limiter_prepare_launch(framegen::make_stream_start_policy({
          .fps = 0,
          .frame_generation_enabled = frame_generation_enabled,
          .gen1_framegen_fix = gen1_framegen_fix,
          .gen2_framegen_fix = gen2_framegen_fix,
          .lossless_scaling_framegen = app.at("lossless_scaling_framegen").get<bool>(),
          .lossless_rtss_limit = rtss_warmup_limit,
          .frame_generation_provider = app.at("frame_generation_provider").get<std::string>(),
          .uses_virtual_display = warmup_uses_virtual,
          .capture_mode = config::video.capture,
          .auto_capture_uses_wgc = platf::dxgi::should_use_wgc_default(),
          .auto_virtual_framegen_limiter = config::frame_limiter.virtual_display_limiter_enabled(),
          .virtual_display_refresh_multiplier = config::frame_limiter.fixed_virtual_display_refresh_multiplier(),
          .virtual_display_fixed_refresh_millihz = config::frame_limiter.fixed_virtual_display_refresh_millihz(),
        }));
        const bool provider_auto = config::frame_limiter.provider.empty() ||
                                   boost::iequals(config::frame_limiter.provider, "auto");
        const bool provider_rtss = boost::iequals(config::frame_limiter.provider, "rtss");
        return rust_rtss_is_configured() && (provider_auto || provider_rtss || frame_generation_enabled || gen1_framegen_fix || gen2_framegen_fix);
#else
        return false;
#endif
      },
    };
    rust_process_init(&platform);
  }

  void start() {
    platf::set_thread_name("nvhttp");
#if defined(_WIN32) || defined(__linux__)
    // The listeners below can accept /launch as soon as they are started.
    // Install the concrete coordinator callbacks before exposing that route.
    register_remote_monitor_runtime();
#endif
    auto shutdown_event = mail::man->event<bool>(mail::shutdown);

    auto port_http = net::map_port(PORT_HTTP);
    auto port_https = net::map_port(PORT_HTTPS);
    auto address_family = net::af_from_enum_string(config::sunshine.address_family);

    bool clean_slate = config::sunshine.flags[config::flag::FRESH_STATE];

    if (!clean_slate) {
      // Do not expose a newly generated uniqueid when durable pairing state is
      // unavailable, but do not exit either: that put the host in a service
      // restart loop and took the Web UI down with it. Keep the rest of the
      // host up and retry until the filesystem or profile issue is repaired.
      std::chrono::seconds retry_delay = 15s;
      while (!load_state()) {
        BOOST_LOG(error) << "Pairing and streaming are unavailable because durable pairing state could not be loaded; retrying in "sv
                         << retry_delay.count() << " seconds."sv;
        if (shutdown_event->view(retry_delay)) {
          return;
        }
        retry_delay = std::min<std::chrono::seconds>(retry_delay * 2, 5min);
      }
    }

    auto pkey = file_handler::read_file(config::nvhttp.pkey.c_str());
    auto cert = file_handler::read_file(config::nvhttp.cert.c_str());
    rust_nvhttp_init(&rust_platform, cert.c_str(), pkey.c_str());
    rust_launch_init(&launch_platform);

    http_server::server_t https_server;
    http_server::server_t http_server;
    thread_pool_util::ThreadPool blocking_route_pool;
    blocking_route_pool.start(1);
    // Discovery routes are observation-only, so they must not queue behind the mutating
    // routes. A launch/resume/cancel handler can hold the lifecycle gate across unbounded
    // work, and on a single FIFO worker that made the host undiscoverable until restart.
    thread_pool_util::ThreadPool discovery_route_pool;
    discovery_route_pool.start(1);
    hardware_metrics::service_t metrics_service {[] {
      return platf::create_host_stats_provider();
    }};
    thread_pool_util::ThreadPool metrics_route_pool;
    metrics_route_pool.start(1);
    auto metrics_busy = std::make_shared<std::atomic_bool>(false);

    auto run_on_blocking_pool = [](thread_pool_util::ThreadPool &pool, auto task) {
      pool.push([task = std::move(task)]() mutable {
        try {
          task();
        } catch (const std::exception &e) {
          BOOST_LOG(error) << "Blocking NVHTTP handler failed: " << e.what();
        } catch (...) {
          BOOST_LOG(error) << "Blocking NVHTTP handler failed with an unknown exception";
        }
      });
    };

    // Reserve before enqueueing, not on the FIFO worker: a GPU ioctl can
    // remain stuck in the kernel even after SIGKILL. Later requests must get
    // a response and must never execute stale mutations after a client timeout.
    auto mutation_admission = std::make_shared<single_flight::admission_t>();
#if defined(__linux__) && !defined(_WIN32)
    auto linux_handoff = std::make_shared<handoff::admission_t>();
#endif
    auto run_blocking_nvhttp = [&blocking_route_pool, run_on_blocking_pool, mutation_admission
#if defined(__linux__) && !defined(_WIN32)
                                , linux_handoff
#endif
    ](auto response, const char *operation, auto task, std::function<void(const dispatch::trace_event_t &)> trace_observer = {}) {
      auto submit = [&blocking_route_pool, run_on_blocking_pool](auto admitted) {
        run_on_blocking_pool(blocking_route_pool, std::move(admitted));
      };
#if defined(__linux__) && !defined(_WIN32)
      if (trace_observer) {
        dispatch::run_handoff(*linux_handoff, submit, std::move(response), operation, std::move(task), {}, std::move(trace_observer));
      } else {
        dispatch::run_handoff(*linux_handoff, submit, std::move(response), operation, std::move(task));
      }
#else
#ifdef _WIN32
      const bool terminal_fenced = std::string_view(operation) == "launch" ||
                                   std::string_view(operation) == "resume" ||
                                   std::string_view(operation) == "cancel";
      if (terminal_fenced) {
        if (trace_observer) {
          dispatch::run_start(*mutation_admission, submit, response, operation, std::move(task), std::move(trace_observer));
        } else {
          dispatch::run_start(*mutation_admission, submit, response, operation, std::move(task));
        }
        return;
      }
#endif
      if (trace_observer) {
        dispatch::run_blocking(*mutation_admission, submit, std::move(response), operation, std::move(task), std::move(trace_observer));
      } else {
        dispatch::run_blocking(*mutation_admission, submit, std::move(response), operation, std::move(task));
      }
#endif
    };

#if defined(__linux__) && !defined(_WIN32)
    auto run_linux_start_nvhttp = [&blocking_route_pool, run_on_blocking_pool, linux_handoff](auto response, const char *operation, auto task,
                                                                                           pending_peer_factory_t peer, std::function<void(const dispatch::trace_event_t &)> trace_observer) {
      auto submit = [&blocking_route_pool, run_on_blocking_pool](auto admitted) {
        run_on_blocking_pool(blocking_route_pool, std::move(admitted));
      };
      dispatch::run_handoff(*linux_handoff, submit, std::move(response), operation, std::move(task), std::move(peer), std::move(trace_observer));
    };
#endif

    auto run_discovery_nvhttp = [&discovery_route_pool, run_on_blocking_pool](auto task) {
      run_on_blocking_pool(discovery_route_pool, std::move(task));
    };

    // The routes Rust answers share the worker and the admission of launch, resume and cancel
    submit_mutation = [&blocking_route_pool, run_on_blocking_pool, mutation_admission
#if defined(__linux__) && !defined(_WIN32)
                       , linux_handoff
#endif
    ]([[maybe_unused]] std::string_view operation, std::function<void(bool canceled)> task) {
      auto submit = [&blocking_route_pool, run_on_blocking_pool](auto admitted) {
        run_on_blocking_pool(blocking_route_pool, std::move(admitted));
      };
#if defined(__linux__) && !defined(_WIN32)
      return linux_handoff->submit(handoff::operation_e::other, submit, [task] {
        task(false);
      }) == handoff::result_e::admitted;
#else
  #ifdef _WIN32
      if (operation == "SleepAccepted") {
        bool admitted = false;
        host_stream_control::submit_start([&](auto guarded) {
          admitted = mutation_admission->try_submit(submit, std::move(guarded));
        }, [task] { task(false); }, [task] { task(true); });
        return admitted;
      }
  #endif
      return mutation_admission->try_submit(submit, [task] {
        task(false);
      });
#endif
    };

    https_server.default_resource["GET"] = not_found<true>;
    https_server.default_resource["POST"] = not_found<true>;
    https_server.resource["^/serverinfo$"]["GET"] = [run_discovery_nvhttp](auto resp, auto req) {
      run_discovery_nvhttp([resp = std::move(resp), req = std::move(req)]() mutable {
        serverinfo<true>(std::move(resp), std::move(req));
      });
    };
    https_server.resource["^/api/hardware-metrics$"]["GET"] =
      [&metrics_service, &metrics_route_pool, metrics_busy, run_on_blocking_pool](auto resp, auto req) {
        const auto access = hardware_metrics_access(req);
        if (!access.enabled || !access.authenticated_viewer) {
          write_hardware_metrics(std::move(resp), {403, {{"error", access.enabled ? "An authenticated viewer is required" : "Hardware metrics are disabled"}}});
          return;
        }
        if (!rtsp_stream::has_running_video_for_client(resolve_client_identity_from_request(req).uuid)) {
          write_hardware_metrics(std::move(resp), {409, {{"error", "An active video stream is required"}}});
          return;
        }
        if (metrics_busy->exchange(true)) {
          write_hardware_metrics(std::move(resp), {503, {{"error", "Hardware metrics are busy"}}});
          return;
        }
        run_on_blocking_pool(metrics_route_pool, [&metrics_service, metrics_busy, resp = std::move(resp), req = std::move(req)]() mutable {
          auto release = util::fail_guard([metrics_busy] {
            metrics_busy->store(false);
          });
          hardware_metrics_query(metrics_service, std::move(resp), std::move(req));
        });
      };
    https_server.resource["^/applist$"]["GET"] = [run_discovery_nvhttp](auto resp, auto req) {
      run_discovery_nvhttp([resp = std::move(resp), req = std::move(req)]() mutable {
        applist(std::move(resp), std::move(req));
      });
    };
    https_server.resource["^/appasset$"]["GET"] = appasset;
    const auto route_stream_start = [run_blocking_nvhttp
#if defined(__linux__) && !defined(_WIN32)
                                     , run_linux_start_nvhttp
#endif
    ](const bool resume) {
      return [=](auto resp, auto req) {
        const auto operation = resume ? "resume" : "launch";
        const auto label = resume ? "Resume" : "launch";
        const auto trace_id = dispatch::next_trace_id();
        BOOST_LOG(info) << "NVHTTP " << label << " trace #" << trace_id << " entered GET /" << operation << " route.";
        const auto trace_observer = [label, trace_id](const dispatch::trace_event_t &event) {
          const auto elapsed = std::chrono::duration_cast<std::chrono::milliseconds>(event.elapsed).count();
          BOOST_LOG(info) << "NVHTTP " << label << " trace #" << trace_id << ' '
                          << dispatch::trace_stage_name(event.stage)
                          << " elapsed_ms=" << elapsed;
        };
#if defined(__linux__) && !defined(_WIN32)
        auto peer = pending_peer(req);
#endif
        auto task = [resume, label, resp, req = std::move(req), trace_id]() mutable {
          (void) rust_process_poll_app();
          const auto lifecycle_wait_started = std::chrono::steady_clock::now();
          auto lifecycle_lock = acquire_stream_start_lifecycle_lock();
          const auto lifecycle_wait = std::chrono::duration_cast<std::chrono::milliseconds>(
                                        std::chrono::steady_clock::now() - lifecycle_wait_started
          )
                                        .count();
          const int current_appid = rust_process_get_app_id();
          BOOST_LOG(info) << "NVHTTP " << label << " trace #" << trace_id
                          << " acquired stream lifecycle gate after " << lifecycle_wait
                          << " ms.";
          const auto local_address = req->local_endpoint().address().to_string();
          const auto remote_address = req->remote_endpoint().address().to_string();
          const rust_stream_request_t stream {
            .query = {req->query_string.data(), req->query_string.size()},
            .grant = req->grant,
            .local_address = {local_address.data(), local_address.size()},
            .remote_address = {remote_address.data(), remote_address.size()},
          };
          rust_launch_start_stream(req->get_handle(), &stream, resume, current_appid, trace_id);
        };
#if defined(__linux__) && !defined(_WIN32)
        run_linux_start_nvhttp(resp, operation, std::move(task), std::move(peer), trace_observer);
#else
        run_blocking_nvhttp(resp, operation, std::move(task), trace_observer);
#endif
      };
    };
    https_server.resource["^/launch$"]["GET"] = route_stream_start(false);
    https_server.resource["^/resume$"]["GET"] = route_stream_start(true);
    https_server.resource["^/cancel$"]["GET"] = [run_blocking_nvhttp](auto resp, auto req) {
      run_blocking_nvhttp(resp, "cancel", [resp, req = std::move(req)]() mutable {
        std::lock_guard lock {launch_request_mutex};
        cancel(std::move(resp), std::move(req));
      });
    };

    http_server.default_resource["GET"] = not_found<false>;
    http_server.default_resource["POST"] = not_found<false>;
    http_server.resource["^/serverinfo$"]["GET"] = [run_discovery_nvhttp](auto resp, auto req) {
      run_discovery_nvhttp([resp = std::move(resp), req = std::move(req)]() mutable {
        serverinfo<false>(std::move(resp), std::move(req));
      });
    };

    const auto bind_address = net::get_bind_address(address_family);
    if (!https_server.start(bind_address, port_https, clipboard_formats_max_bytes + 1024U * 1024U, cert.c_str(), pkey.c_str(), true) ||
        !http_server.start(bind_address, port_http, 256U * 1024U)) {
      BOOST_LOG(fatal) << "Couldn't start http server on ports ["sv << port_http << ", "sv << port_https << ']';
      shutdown_event->raise(true);
    }
#ifdef _WIN32
    platf::hotkey::start_end_stream_hotkey();
    auto stop_hotkey = util::fail_guard([] { platf::hotkey::stop_end_stream_hotkey(); });
#endif

    // Wait for any event
    shutdown_event->view();

#if defined(__linux__) && !defined(_WIN32)
    linux_handoff->stop();
#endif
#ifdef __linux__
    if (const char *machine_host = std::getenv("VIBESHINE_MACHINE_HOST"); machine_host && machine_host[0] == '1' && machine_host[1] == '\0') {
      // Publish the handoff fence before any session destructor can recompose,
      // restore, or disconnect a compositor-owned output.
      rust_linux_display_preserve_for_shutdown();
    }
#endif

#ifdef _WIN32
    platf::hotkey::stop_end_stream_hotkey();
    stop_hotkey.disable();
#endif
    https_server.stop();
    http_server.stop();
    submit_mutation = {};
    blocking_route_pool.stop();
    blocking_route_pool.join();
    discovery_route_pool.stop();
    discovery_route_pool.join();
    metrics_route_pool.stop();
    metrics_route_pool.join();
    {
      std::unique_lock<std::mutex> lifecycle_lock(stream_lifecycle_mutex());
      (void) stream::session::finalize_shared_runtime_if_idle("shutdown", {.force_display_revert_when_idle = true});
    }
    rtsp_stream::terminate_sessions(false);
    remote_session::notify_monitor_shutdown();
#if defined(_WIN32) || defined(__linux__)
    cleanup_virtual_display_if_idle();
#endif
    remote_session::register_monitor_runtime_hooks({});
  }

  bool erase_all_clients() {
    host_stream_control::activity_guard_t activity;
    if (!activity) return false;

    std::vector<std::string> uuids;
    {
      std::lock_guard layout_lock(display_layout_mutex);
      rust_state_paths_t storage;
      std::string json;
      if (!rust_clients_clear(get_persisted_paths(storage), &json, rust_write_string)) {
        return false;
      }
      uuids = nlohmann::json::parse(json).get<std::vector<std::string>>();
      remote_display_topology::instance().set_layout(nlohmann::json {});
    }
    // Every launch/resume handler holds this gate from before identity lookup
    // through pending RTSP insertion. Clearing the authority first and then
    // crossing the gate is a non-blocking admission barrier: earlier handlers
    // finish, later handlers fail live revalidation, and teardown joins happen
    // only after the gate is released.
    {
      auto admission_barrier = acquire_stream_start_lifecycle_lock();
    }
    for (const auto &uuid : uuids) {
      (void) rtsp_stream::disconnect_client_sessions(uuid);
      remote_session::notify_monitor_unpair(uuid);
      rust_remote_forget_client(uuid.c_str());
    }
#if defined(_WIN32) || defined(__linux__)
    cleanup_virtual_display_if_idle();
#endif
    return save_state();
  }

  bool update_device_info(
    const std::string &uuid,
    const std::string &name,
    const std::string &display_mode,
    const std::string &output_name_override,
    const bool always_use_virtual_display,
    const std::string &virtual_display_mode,
    const std::string &virtual_display_layout,
    std::optional<std::unordered_map<std::string, std::string>> config_overrides,
    const bool prefer_10bit_sdr,
    const std::optional<std::string> hdr_profile,
    const std::optional<bool> requested_resolution_only
  ) {
    if (uuid.empty()) {
      return false;
    }

    const auto trimmed_name = boost::algorithm::trim_copy(name);
    if (trimmed_name.size() > pairing_policy::max_paired_client_name_length) {
      BOOST_LOG(warning) << "Refusing oversized paired client name for '" << uuid << "'.";
      return false;
    }
    if (is_placeholder_client_name(trimmed_name)) {
      BOOST_LOG(warning) << "Refusing to update paired client '" << uuid << "' to reserved name '" << trimmed_name << "'.";
      return false;
    }
    const auto trimmed_display_mode = boost::algorithm::trim_copy(display_mode);
    const auto trimmed_output_override = boost::algorithm::trim_copy(output_name_override);
    const auto trimmed_vd_mode = boost::algorithm::trim_copy(virtual_display_mode);
    const auto trimmed_vd_layout = boost::algorithm::trim_copy(virtual_display_layout);
    if (config_overrides) {
      std::unordered_map<std::string, std::string> normalized_overrides;
      config::merge_config_overrides(normalized_overrides, *config_overrides);
      config_overrides = std::move(normalized_overrides);
    }

    nlohmann::json patch {
      {"name", trimmed_name},
      {"display_mode", trimmed_display_mode},
      {"always_use_virtual_display", always_use_virtual_display},
      {"output_name_override", always_use_virtual_display ? "" : trimmed_output_override},
      {"virtual_display_mode", trimmed_vd_mode},
      {"virtual_display_layout", trimmed_vd_layout},
      {"prefer_10bit_sdr", prefer_10bit_sdr},
    };
    if (requested_resolution_only) {
      patch["requested_resolution_only"] = *requested_resolution_only;
    }
    if (config_overrides) {
      patch["config_overrides"] = *config_overrides;
    }
    if (hdr_profile) {
      patch["hdr_profile"] = boost::algorithm::trim_copy(*hdr_profile);
    }
    const bool updated = rust_clients_update(uuid.c_str(), patch.dump().c_str());
    if (updated) {
      save_state();
    }
    return updated;
  }

  bool set_client_hdr_profile(const std::string &uuid, const std::string &hdr_profile) {
    const nlohmann::json patch {{"hdr_profile", boost::algorithm::trim_copy(hdr_profile)}};
    const bool updated = !uuid.empty() && rust_clients_update(uuid.c_str(), patch.dump().c_str());
    if (updated) {
      save_state();
    }
    return updated;
  }

  void revoke_paired_client_access(const std::string_view uuid) {
    host_stream_control::activity_guard_t activity;
    if (!activity) return;
    // The caller has already disabled or removed the live pairing record.
    // Cross the launch/resume gate before scanning sessions so any handler
    // that copied the old identity either fails its final live recheck or has
    // published a pending session that the scan below will remove. Never hold
    // this gate across the potentially blocking stream joins.
    {
      auto admission_barrier = acquire_stream_start_lifecycle_lock();
    }
    (void) rtsp_stream::disconnect_client_sessions(std::string {uuid});
    remote_session::notify_monitor_unpair(uuid);
    rust_remote_forget_client(std::string {uuid}.c_str());
#if defined(_WIN32) || defined(__linux__)
    cleanup_virtual_display_if_idle();
#endif
  }

  namespace {
    // -1 if refused or unknown, else whether it was saved. A failed save never expands authority.
    int set_client_flag(std::string_view uuid, const char *field, bool value, bool &previous) {
      rust_state_paths_t storage;
      const auto paths = get_persisted_paths(storage);
      std::lock_guard state_lock(statefile::state_mutex());
      return rust_clients_set(paths, std::string {uuid}.c_str(), field, value, &previous);
    }
  }  // namespace

  bool set_client_enabled(std::string_view uuid, bool enabled) {
    host_stream_control::activity_guard_t activity;
    if (!activity) return false;
    bool previously_enabled = false;
    const auto result = set_client_flag(uuid, "enabled", enabled, previously_enabled);
    if (result < 0) {
      return false;
    }
    const bool persisted = result == 1;
    if (!enabled || (!persisted && !previously_enabled)) {
      revoke_paired_client_access(uuid);
    }
    return persisted;
  }

  bool set_client_sleep_allowed(std::string_view uuid, bool allowed) {
    bool previous = false;
    return set_client_flag(uuid, "allow_sleep", allowed, previous) == 1;
  }

  bool set_client_clipboard_allowed(std::string_view uuid, bool allowed) {
    bool previous = false;
    return set_client_flag(uuid, "allow_clipboard", allowed, previous) == 1;
  }

  bool set_client_windows_allowed(std::string_view uuid, bool allowed) {
    bool previous = false;
    return set_client_flag(uuid, "allow_windows", allowed, previous) == 1;
  }

  bool set_client_admin_allowed(std::string_view uuid, bool allowed) {
    bool previous = false;
    return set_client_flag(uuid, "allow_admin", allowed, previous) == 1;
  }

  bool disconnect_client(const std::string &uuid) {
    host_stream_control::activity_guard_t activity;
    if (!activity) return false;
    // Capture the generation before stopping transport. The join path may
    // retain it for Resume, while a newer launch admitted after this point
    // must never be released by this disconnect request.
    const auto monitor_generation = config::video.remote_monitor_disconnect_on_client_disconnect ?
                                      remote_owner_generation(uuid, remote_session::role_e::monitor) :
                                      std::nullopt;
    const auto disconnect = rtsp_stream::disconnect_client_sessions_with_result(uuid, true);
    // The result is the pending-map removal linearization point. Never look
    // up the current Input owner here: a newer generation may have been
    // admitted after the RTSP critical section and must survive.
    std::vector<rtsp_stream::pending_policy::pending_owner_t> removed;
    for (std::size_t i = 0; i < disconnect.pending_roles.size(); ++i) {
      removed.push_back({.role = disconnect.pending_roles[i], .client_uuid = uuid, .generation = disconnect.pending_generations[i]});
    }
    for (const auto &owner : rtsp_stream::pending_policy::disconnect_input_owners_to_forget(removed)) {
      forget_remote_owner(owner.client_uuid, owner.role, owner.generation);
    }

    bool monitor_disconnected = false;
    if (monitor_generation) {
      std::unique_lock lifecycle_lock {stream_lifecycle_mutex()};
      // An active session may already have released this generation while it
      // joined above. Recheck under the lifecycle gate so this path handles
      // only retained/pending ownership and never repeats or reaches into a
      // newer Remote Monitor launch.
      if (remote_owner_generation(uuid, remote_session::role_e::monitor) != monitor_generation) {
        return disconnect.disconnected;
      }
      const bool released = remote_session::release_monitor(uuid, *monitor_generation, "Paired client disconnected");
      if (released) {
        forget_remote_owner(uuid, remote_session::role_e::monitor, *monitor_generation);
      }
#if defined(_WIN32) || defined(__linux__)
      cleanup_virtual_display_if_idle_locked();
#endif
      monitor_disconnected = released;
    }
    return disconnect.disconnected || monitor_disconnected;
  }

  // (Windows-only) display_helper_integration is included above

  bool unpair_client(const std::string_view uuid) {
    host_stream_control::activity_guard_t activity;
    if (!activity) return false;

    {
      std::lock_guard layout_lock(display_layout_mutex);
      rust_state_paths_t storage;
      if (!rust_clients_remove(get_persisted_paths(storage), std::string {uuid}.c_str())) {
        return false;
      }
      auto layout = remote_display_topology::remove_client_from_layout(get_layout(), std::string {uuid});
      rust_clients_set_layout(layout.dump().c_str());
      remote_display_topology::instance().set_layout(std::move(layout));
    }
    revoke_paired_client_access(uuid);
    return save_state();
  }
}  // namespace nvhttp
