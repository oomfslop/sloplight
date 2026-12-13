/**
 * @file src/display_helper_integration.h
 * @brief Cross-platform display helper integration, including Linux session-helper restoration.
 */
#pragma once

#include "src/config.h"
#include "src/display_helper_builder.h"
#include "src/rtsp.h"

#include "src/display_types.h"
#include <optional>

#ifdef _WIN32

  #include "src/display_device.h"
  #include "src/rust.h"

  #include <chrono>
  #include <cstdint>
  #include <functional>
  #include <nlohmann/json.hpp>
  #include <string>
  #include <vector>

namespace display_helper_integration {
  enum class ApplyRetryPolicy {
    Full,
    StreamStart
  };

  enum class RevertOwnershipPolicy {
    AllOwnersMustRelease,
    RetainPausedNormalGame,
  };

  enum class FinalRestoreDisplayPolicy {
    Retain,
    RemoveAfterRestore,
  };

  // APPLY and its verification share this budget, so capture can begin before the client's
  // first-video timeout
  inline constexpr auto kStreamStartApplyVerificationTimeout = std::chrono::seconds(8);

  inline bool apply(
    const DisplayApplyRequest &request,
    std::nullptr_t = nullptr,
    const std::function<bool()> &cancellation_predicate = {},
    ApplyRetryPolicy retry_policy = ApplyRetryPolicy::Full,
    std::chrono::steady_clock::time_point startup_deadline = {},
    bool shutdown_class_caller = false
  ) {
    return rust_display_apply(
      serialize(request).c_str(),
      rust_cancel_of(cancellation_predicate),
      retry_policy == ApplyRetryPolicy::StreamStart,
      startup_deadline == std::chrono::steady_clock::time_point {} ? -1 : rust_deadline_of(startup_deadline),
      shutdown_class_caller
    );
  }

  inline bool revert(
    bool prefer_golden_if_current_missing = true,
    bool override_managed_ownership = false,
    bool allow_disabled_recovery = false,
    std::nullptr_t = nullptr,
    RevertOwnershipPolicy ownership_policy = RevertOwnershipPolicy::AllOwnersMustRelease,
    FinalRestoreDisplayPolicy display_policy = FinalRestoreDisplayPolicy::Retain
  ) {
    return rust_display_revert(
      prefer_golden_if_current_missing,
      override_managed_ownership,
      allow_disabled_recovery,
      ownership_policy == RevertOwnershipPolicy::RetainPausedNormalGame,
      display_policy == FinalRestoreDisplayPolicy::RemoveAfterRestore
    );
  }

  inline bool disarm_pending_restore(
    const std::function<bool()> &cancellation_predicate = {},
    std::chrono::steady_clock::time_point operation_deadline = std::chrono::steady_clock::time_point::max(),
    bool reconnect_for_stream_start = false
  ) {
    return rust_display_disarm(rust_cancel_of(cancellation_predicate), rust_deadline_of(operation_deadline), reconnect_for_stream_start);
  }

  inline bool restore_in_progress(
    const std::function<bool()> &cancellation_predicate = {},
    std::chrono::steady_clock::time_point operation_deadline = std::chrono::steady_clock::time_point::max()
  ) {
    return rust_display_is_restore_in_progress(rust_cancel_of(cancellation_predicate), rust_deadline_of(operation_deadline));
  }

  inline bool snapshot_current_display_state(
    const std::function<bool()> &cancellation_predicate = {},
    std::chrono::steady_clock::time_point operation_deadline = std::chrono::steady_clock::time_point::max()
  ) {
    return rust_display_snapshot(rust_cancel_of(cancellation_predicate), rust_deadline_of(operation_deadline));
  }

  inline bool apply_pending_if_ready(const std::function<bool()> &cancellation_predicate = {}) {
    return rust_display_apply_pending(rust_cancel_of(cancellation_predicate));
  }

  inline std::optional<display_device::EnumeratedDeviceList> enumerate_devices(
    display_device::DeviceEnumerationDetail detail = display_device::DeviceEnumerationDetail::Minimal
  ) {
    return display_device::enum_available_devices(detail, true).value_or(display_device::EnumeratedDeviceList {});
  }

  inline std::string enumerate_devices_json(
    display_device::DeviceEnumerationDetail detail = display_device::DeviceEnumerationDetail::Minimal
  ) {
    auto devices = *enumerate_devices(detail);
    if (detail == display_device::DeviceEnumerationDetail::Minimal) {
      std::erase_if(devices, [](const auto &device) {
        return !device.m_info;
      });
    }
    return nlohmann::json(devices).dump(2);
  }

  inline std::optional<std::vector<std::vector<std::string>>> capture_current_topology() {
    std::string json;
    rust_display_get_topology(&json, rust_write_string);
    return nlohmann::json::parse(json).get<std::vector<std::vector<std::string>>>();
  }

  // Without our virtual displays: capability discovery may keep one the stream replaces
  inline std::optional<std::vector<std::vector<std::string>>> capture_physical_topology() {
    std::string json;
    rust_display_get_physical_topology(&json, rust_write_string);
    return nlohmann::json::parse(json).get<std::vector<std::vector<std::string>>>();
  }

  // A remote-monitor composition, never a stream APPLY or REVERT
  inline bool apply_remote_composed_topology(const DisplayTopologyDefinition &topology) {
    return rust_display_apply_remote_topology(nlohmann::json {
      {"topology", topology.topology},
      {"monitor_positions", topology.monitor_positions},
      {"primary_device", topology.primary_device.value_or("")},
    }
                                                .dump()
                                                .c_str());
  }

  // False unless the requested state was verified
  inline bool apply_remote_monitor_hdr_state(const std::string &device_id, bool enabled, bool allow_mutation) {
    const auto mutation = rust_enter_display_mutation();
    return !device_id.empty() && mutation && rust_display_apply_hdr_state(device_id.c_str(), enabled, allow_mutation);
  }

  inline bool has_pending_apply() {
    return rust_display_has_pending_apply();
  }

  inline void clear_pending_apply() {
    rust_display_clear_pending_apply();
  }

  inline void cancel_final_restore_display_removal() {
    rust_display_cancel_final_restore_removal();
  }

  inline bool maintenance_available() {
    return rust_display_is_maintenance_available();
  }

  inline bool export_golden_restore() {
    return rust_display_export_golden();
  }

  inline bool reset_persistence() {
    return rust_display_reset_persistence();
  }

  inline std::int64_t ms_since_last_apply() {
    return rust_display_get_ms_since_apply();
  }

  inline void start_watchdog() {
    rust_display_start_watchdog();
  }

  inline void stop_watchdog(bool force = false) {
    rust_display_stop_watchdog(force);
  }
}  // namespace display_helper_integration

#elif defined(__linux__)

  #include "src/platform/linux/display.h"

namespace display_helper_integration {
  inline bool apply(const DisplayApplyRequest &request) {
    if (request.action == DisplayApplyAction::Revert) {
      return rust_linux_display_revert();
    }
    if (!request.session) {
      return request.action == DisplayApplyAction::Skip;
    }
    // Linux applies and verifies synchronously, then publishes the verified
    // HDR/readiness state back into the live launch session.
    return request.mutable_session &&
           platf::linux_display::apply_session(*request.mutable_session);
  }

  inline bool revert(bool = false) {
    // Match Windows: success means the helper restore request was accepted.
    return rust_linux_display_revert();
  }

  inline bool export_golden_restore() {
    return false;
  }

  inline bool reset_persistence() {
    return rust_linux_display_reset_persistence();
  }

  inline bool suppress_fallback() {
    return true;
  }

  inline std::string enumerate_devices_json(
    display_device::DeviceEnumerationDetail detail = display_device::DeviceEnumerationDetail::Minimal
  ) {
    return platf::linux_display::enumerate_devices_json(detail);
  }

  inline std::optional<display_device::EnumeratedDeviceList> enumerate_devices(
    display_device::DeviceEnumerationDetail detail = display_device::DeviceEnumerationDetail::Minimal
  ) {
    return platf::linux_display::enumerate_devices(detail);
  }
}  // namespace display_helper_integration

#else

namespace display_helper_integration {
  // Non-Windows: No-op implementations that allow callers to fallback to in-process logic
  inline bool apply(const DisplayApplyRequest &) {
    return false;
  }

  inline bool revert(bool = false) {
    return false;
  }

  inline bool export_golden_restore() {
    return false;
  }

  inline bool reset_persistence() {
    return false;
  }

  inline bool suppress_fallback() {
    return false;
  }

  inline std::string enumerate_devices_json(
    [[maybe_unused]] display_device::DeviceEnumerationDetail detail = display_device::DeviceEnumerationDetail::Minimal
  ) {
    return "[]";
  }

  inline std::optional<display_device::EnumeratedDeviceList> enumerate_devices(
    [[maybe_unused]] display_device::DeviceEnumerationDetail detail = display_device::DeviceEnumerationDetail::Minimal
  ) {
    return std::nullopt;
  }
}  // namespace display_helper_integration

#endif
