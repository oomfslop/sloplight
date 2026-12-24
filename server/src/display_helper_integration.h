/**
 * @file src/display_helper_integration.h
 * @brief Windows display helper integration.
 */
#pragma once

#include "src/display_device.h"
#include "src/rust.h"

#include <chrono>
#include <cstdint>
#include <optional>

namespace display_helper_integration {
  inline std::optional<display_device::EnumeratedDeviceList> enumerate_devices(
    display_device::DeviceEnumerationDetail detail = display_device::DeviceEnumerationDetail::Minimal
  ) {
    return display_device::enum_available_devices(detail, true).value_or(display_device::EnumeratedDeviceList {});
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
