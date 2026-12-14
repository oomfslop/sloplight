/**
 * @file src/platform/linux/display.cpp
 * @brief Host callbacks for the Linux session displays in Rust.
 */
#include "display.h"
#include "display_restore_capture.h"

#include "src/config.h"
#include "src/display_device.h"
#include "src/nvhttp.h"
#include "src/rtsp.h"
#include "src/session_display_policy.h"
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
        .has_capture_owner = [] {
          return stream::session::has_capture_runtime_owner();
        },
        .has_remote_monitor = [] {
          return rust_topology_has_monitor_owner();
        },
        // The stream query covers pending launches, startup, active capture and teardown. A
        // paused app can keep its managed identity after capture ends.
        .has_recovery_owner = [] {
          return stream::session::has_capture_runtime_owner() ||
                 rust_process_get_app_id() > 0 ||
                 rust_topology_has_live_owner() ||
                 rust_topology_has_monitor_owner() ||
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
          rust_topology_complete_restored_cleanup();
        },
        .shutdown_topology = [] {
          rust_topology_shutdown(true);
        },
        .is_gamescope_selected = [] {
#ifdef SUNSHINE_BUILD_GAMESCOPE
          return platf::gamescope_capture_selected();
#else
          return false;
#endif
        },
      });
      return true;
    }();

    std::optional<std::string> read_string(const std::function<bool(void *, rust_write_bytes_t)> &read) {
      std::string result;
      return read(&result, rust_write_string) ? std::make_optional(std::move(result)) : std::nullopt;
    }
  }  // namespace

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

  std::optional<display_target::observation_t> observe_exact_target(const display_target::descriptor_t &target) {
    if (target.platform != display_target::platform_e::linux_drm) return std::nullopt;
    rust_display_mode_t mode {};
    std::string output;
    auto *hold = rust_linux_display_observe_target(target.kind == display_target::kind_e::shared_virtual, target.exact_id.c_str(), &mode, &output, rust_write_string);
    if (!hold) return std::nullopt;
    return display_target::observation_t {target, {mode.width, mode.height, mode.refresh_millihz, mode.hdr}, std::move(output), std::shared_ptr<void>(hold, rust_display_power_release)};
  }
}  // namespace platf::linux_display
