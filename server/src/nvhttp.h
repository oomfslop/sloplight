/**
 * @file src/nvhttp.h
 * @brief Declarations for the nvhttp (GameStream) server.
 */
// macros
#pragma once

// standard includes
#include <chrono>
#include <cstdint>
#include <functional>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <unordered_map>

// lib includes
#include <boost/property_tree/ptree.hpp>
#include <nlohmann/json.hpp>

// local includes
#include "crypto.h"
#include "http_server.h"
#include "rust.h"
#include "thread_safe.h"

/**
 * @brief Contains all the functions and variables related to the nvhttp (GameStream) server.
 */
namespace nvhttp {

  /**
   * @brief The protocol version.
   * @details The version of the GameStream protocol we are mocking.
   * @note The negative 4th number indicates to Moonlight that this is Sunshine.
   */
  constexpr auto VERSION = "7.1.431.-1";

  /**
   * @brief The GFE version we are replicating.
   */
  constexpr auto GFE_VERSION = "3.23.0.74";

  /**
   * @brief The HTTP port, as a difference from the config port.
   */
  constexpr auto PORT_HTTP = 0;

  /**
   * @brief The HTTPS port, as a difference from the config port.
   */
  constexpr auto PORT_HTTPS = -5;

  /**
   * @brief Start the nvhttp server.
   * @examples
   * nvhttp::start();
   * @examples_end
   */
  void start();

  // Remote Input has no retained resource; its catalogue ownership ends with
  // the exact transport generation that created it.
  void notify_remote_input_transport_lost(std::string_view client_uuid, std::uint64_t generation);
  void notify_remote_monitor_released(std::string_view client_uuid, std::uint64_t generation);
  void reconcile_remote_monitor_owners();
  // Conservative ownership observation for automatic display recovery. Call
  // under stream_lifecycle_mutex() so a fresh remote-role launch cannot enter
  // between this check and a guarded display mutation.
  bool has_remote_role_owner();

  /**
   * @brief Pick the client label used for display-facing behavior.
   */
  std::string display_client_name_for_session(const std::string &paired_name, const std::string &device_name, const std::string &host_name);

  /**
   * @brief Remove single client.
   * @param uuid The UUID of the client to remove.
   * @examples
   * nvhttp::unpair_client("4D7BB2DD-5704-A405-B41C-891A022932E1");
   * @examples_end
   */
  bool unpair_client(std::string_view uuid);

  /**
   * @brief Enable or disable a client.
   * @param uuid The UUID of the client.
   * @param enabled Whether the client should be enabled.
   * @return true if the client was found and updated.
   */
  bool set_client_enabled(std::string_view uuid, bool enabled);
  // Administrator opt-in, separate from permission to stream. New and legacy
  // pairings deny power control unless this grant was explicitly persisted.
  bool set_client_sleep_allowed(std::string_view uuid, bool allowed);
  // Administrator opt-in for Apollo-style clipboard sync (GET/POST
  // /actions/clipboard) by this client while it is streaming. Off by default.
  bool set_client_clipboard_allowed(std::string_view uuid, bool allowed);
  // Administrator opt-in for app-window streaming: listing the host's
  // windows, fetching their icons, acting on them (/actions/windows). Off by default.
  bool set_client_windows_allowed(std::string_view uuid, bool allowed);
  // Administrator opt-in for the web UI through the paired connection (/admin). Off by default.
  bool set_client_admin_allowed(std::string_view uuid, bool allowed);

  /**
   * @brief Get all paired clients.
   * @return The list of all paired clients.
   * @examples
   * nlohmann::json clients = nvhttp::get_all_clients();
   * @examples_end
   */
  nlohmann::json get_all_clients();

  nlohmann::json get_remote_display_layout();
  bool set_remote_display_layout(const nlohmann::json &layout, std::string &error);

  /**
   * @brief Record a client's last seen time (seconds since epoch).
   */
  void mark_client_last_seen(const std::string &uuid);

  /**
   * @brief Update stored settings for a paired client.
   * @return True if the client was found and updated.
   */
  bool update_device_info(
    const std::string &uuid,
    const std::string &name,
    const std::string &display_mode,
    const std::string &output_name_override,
    bool always_use_virtual_display,
    const std::string &virtual_display_mode,
    const std::string &virtual_display_layout,
    std::optional<std::unordered_map<std::string, std::string>> config_overrides,
    bool prefer_10bit_sdr,
    std::optional<std::string> hdr_profile,
    std::optional<bool> requested_resolution_only = std::nullopt
  );

  /**
   * @brief Disconnect any active sessions for a paired client.
   * @return True if one or more sessions were stopped.
   */
  bool disconnect_client(const std::string &uuid);

  /**
   * @brief Serialize shared stream start and final teardown.
   *
   * Acquire after the RTSP launch-request mutex, before protocol capture locks.
   * Starts hold it from their first idle-state observation through pending-owner
   * publication; final teardown holds it through its shared cleanup decision.
   */
  std::mutex &stream_lifecycle_mutex();

#ifdef _WIN32
  /** End all transports, pending launches and the app, then restore displays.
   * Revalidate the pinned local helper after draining in-flight starts.
   */
  void terminate_all_streams_from_host(const std::function<bool()> &authorized);
#endif

  /**
   * @brief Persist a per-client HDR color profile selection (Windows only).
   * @return True if the client was found and updated.
   */
  bool set_client_hdr_profile(const std::string &uuid, const std::string &hdr_profile);

  /**
   * @brief Remove all paired clients.
   * @return True only when the cleared machine pairing state was persisted.
   * @examples
   * nvhttp::erase_all_clients();
   * @examples_end
   */
  bool erase_all_clients();

  /**
   * @brief Persist current nvhttp-related state (paired clients, update subsystem markers, etc.).
   * @note Exposed so subsystems (e.g. update) can trigger a save after mutating persisted fields.
   */
  bool save_state();
}  // namespace nvhttp
