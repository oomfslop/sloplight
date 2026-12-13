#pragma once

#include <boost/property_tree/ptree_fwd.hpp>
#include <mutex>
#include <optional>
#include <string>
#include <vector>

#include "rust.h"

namespace statefile {

  enum class json_load_result_e {
    loaded,
    missing,
    corrupt,
    failed,
  };

  const std::string &sunshine_state_path();

  const std::string &vibeshine_state_path();

  /** Valid until the configured paths change. */
  rust_state_paths_t paths();

  std::mutex &state_mutex();

  /**
   * @brief Write a property-tree JSON file through a temporary file and atomic replace.
   *
   * Callers updating shared Sunshine/Vibeshine state hold state_mutex() around their
   * read/modify/write transaction. The primary and auxiliary state are validated
   * and their .bak recovery copies refreshed.
   */
  void write_json_atomic(const std::string &path, const boost::property_tree::ptree &tree);

  /** Read without changing the file; the auxiliary state recovers from its .bak. Caller holds state_mutex(). */
  json_load_result_e load_json(const std::string &path, boost::property_tree::ptree &tree);

  /**
   * @brief Load a JSON file before a read/modify/write update. Caller holds state_mutex().
   *
   * Primary and auxiliary state recover from validated backups and fail closed without
   * a usable snapshot. Other malformed files are quarantined and yield an empty tree.
   * Returns false when the caller must not overwrite the file.
   */
  bool load_json_for_update(const std::string &path, boost::property_tree::ptree &tree);

  /**
   * @brief Best-effort repair for Windows config ACL inheritance.
   *
   * A previous session history build could protect the shared config directory
   * while tightening the history database. This restores inheritance on the
   * shared config directory and known mutable config/state files without
   * touching intentionally private subdirectories such as credentials.
   */
  void repair_config_permissions();

  /** Restore the configured credential file before HTTP initialization. Locks state_mutex(). */
  bool recover_credentials();

  void migrate_recent_state_keys();

  /**
   * @brief Apply a restrictive, non-inherited ACL to a directory holding private key
   *        material (LocalSystem + Administrators full control, inheritance disabled).
   *
   * This is the runtime backstop for the credentials directory: it ensures the host
   * TLS private key is never left world-readable even if the installer's ACL-hardening
   * step is skipped or fails. Returns whether the restrictive ACL was applied and
   * verified; always succeeds without changing permissions on non-Windows.
   */
  [[nodiscard]] bool secure_private_directory(const std::string &path);

  /**
   * @brief Persist the snapshot exclusion device list to vibeshine_state.json.
   * @param devices List of device IDs to exclude from display snapshots.
   *
   * This is called when config is saved/applied so that the display helper
   * can read the exclusion list directly without depending on IPC from Sunshine.
   */
  void save_snapshot_exclude_devices(const std::vector<std::string> &devices);

  /**
   * @brief Load the snapshot exclusion device list from vibeshine_state.json.
   * @return The list of device IDs to exclude, or an empty vector if not found.
   */
  std::vector<std::string> load_snapshot_exclude_devices();

  /**
   * @brief Remember a Sunshine-managed virtual display device id in vibeshine_state.json.
   * @param device_id Device id of a virtual display created/resolved for a session.
   *
   * The display helper merges this list into its snapshot exclusions so virtual
   * displays are never captured into (or restored from) display baselines, even
   * when the virtual monitor uses a custom EDID the helper cannot classify.
   */
  void remember_virtual_display_device(const std::string &device_id);

  /**
   * @brief Load the remembered virtual display device ids from vibeshine_state.json.
   * @return The list of device IDs, or an empty vector if not found.
   */
  std::vector<std::string> load_virtual_display_devices();

  /** Persist the resolved golden restore preference for standalone boot recovery. */
  void save_display_restore_preference(bool always_restore_from_golden);

  /** Persist a compositor scale selected for a stable virtual-display owner. */
  void save_virtual_display_scale(const std::string &identity, double scale);

  /** Persist the GUID of the last created SudoVDA display. */
  void save_virtual_display_guid(const std::string &guid);

  /** Load the last compositor scale selected for a stable virtual-display owner. */
  std::optional<double> load_virtual_display_scale(const std::string &identity);

  /** Persist/clear a bounded Linux desktop baseline through the atomic state writer. */
  bool save_linux_display_snapshot(const std::optional<std::string> &snapshot);

  /** Read the Linux baseline; topology/schema/session validation belongs to its consumer. */
  std::optional<std::string> load_linux_display_snapshot();

  /** Clear retained virtual-display scales when display state is reset. */
  void clear_virtual_display_scales();

}  // namespace statefile
