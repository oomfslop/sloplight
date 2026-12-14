/**
 * @file src/platform/linux/display.h
 * @brief Host callbacks for the Linux session displays in Rust.
 */
#pragma once

#include "src/display_target_lease.h"
#include "src/display_types.h"
#include "src/remote_display_topology.h"
#include "src/rust.h"

#include <memory>
#include <optional>
#include <string>
#include <vector>

namespace platf::linux_display {
  std::optional<display_device::EnumeratedDeviceList> enumerate_devices(display_device::DeviceEnumerationDetail detail);
  std::string enumerate_devices_json(display_device::DeviceEnumerationDetail detail);
  std::string capture_target(const std::string &requested_output);
  std::optional<std::string> output_for_client(const std::string &client_uuid);

  void remote_resolve_mode(const std::string &client_uuid, remote_display_topology::mode_t &mode);
  bool remote_apply_composed_topology(const std::vector<remote_display_topology::node_t> &nodes);
  std::optional<std::string> remote_exact_capture_output(const std::string &client_uuid, const remote_display_topology::mode_t &mode);
  std::optional<display_target::observation_t> observe_exact_target(const display_target::descriptor_t &target);
}  // namespace platf::linux_display
