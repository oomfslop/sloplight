/**
 * @file src/platform/windows/misc.h
 * @brief Miscellaneous declarations for Windows.
 */
#pragma once

// standard includes
#include <chrono>
#include <cstdint>
#include <filesystem>
#include <functional>
#include <optional>
#include <string>
#include <string_view>
#include <system_error>
#include <vector>

// lib includes

// platform includes
#include <WinSock2.h>
#include <Windows.h>
#include <winnt.h>

#include "utf_utils.h"

namespace platf {
  /// Bind the calling thread to the input desktop, retaining its owned handle.
  bool syncThreadDesktop();

  /**
   * @brief Convert a UTF-8 string into a UTF-16 wide string.
   * @param string The UTF-8 string.
   * @return The converted UTF-16 wide string.
   */
  inline std::wstring from_utf8(const std::string &string) {
    return utf_utils::from_utf8(string);
  }

  /**
   * @brief Convert a UTF-16 wide string into a UTF-8 string.
   * @param string The UTF-16 wide string.
   * @return The converted UTF-8 string.
   */
  inline std::string to_utf8(const std::wstring &string) {
    return utf_utils::to_utf8(string);
  }

  /**
   * @brief Check if the current process is running under the SYSTEM account.
   */
  bool is_running_as_system();

  /** `sunshine --clipboard-read <max bytes>`: writes the clipboard to stdout as platf::get_clipboard_formats encodes it. */
  int run_clipboard_read_command(std::size_t max_bytes);

  /**
   * @brief Launch a process with user impersonation (for use when running as SYSTEM).
   * @param elevated Specify whether to elevate the process.
   * @param cmd The command to run.
   * @param start_dir The working directory for the new process.
   * @param creation_flags The creation flags for CreateProcess().
   * @param startup_info The startup info structure for the new process.
   * @param process_info The process information structure to receive results.
   * @param ec A reference to an error code that will store any error that occurred.
   * @return `true` if the process was launched successfully, `false` otherwise.
   */
  bool launch_process_with_impersonation(bool elevated, const std::string &cmd, const std::wstring &start_dir, DWORD creation_flags, STARTUPINFOEXW &startup_info, PROCESS_INFORMATION &process_info, std::error_code &ec);

  /**
   * @brief Launch a process without impersonation (for use when running as regular user).
   * @param cmd The command to run.
   * @param start_dir The working directory for the new process.
   * @param creation_flags The creation flags for CreateProcess().
   * @param startup_info The startup info structure for the new process.
   * @param process_info The process information structure to receive results.
   * @param ec A reference to an error code that will store any error that occurred.
   * @return `true` if the process was launched successfully, `false` otherwise.
   */
  bool launch_process_without_impersonation(const std::string &cmd, const std::wstring &start_dir, DWORD creation_flags, STARTUPINFOEXW &startup_info, PROCESS_INFORMATION &process_info, std::error_code &ec);

  /**
   * @brief Create a `STARTUPINFOEXW` structure for launching a process.
   * @param file A pointer to a `FILE` object that will be used as the standard output and error for the new process, or null if not needed.
   * @param ec A reference to a `std::error_code` object that will store any error that occurred during the creation of the structure.
   * @return A structure that contains information about how to launch the new process.
   */
  STARTUPINFOEXW create_startup_info(FILE *file, std::error_code &ec);

  /**
   * @brief Free the attribute list allocated in create_startup_info.
   * @param list The attribute list to free.
   */
  void free_proc_thread_attr_list(LPPROC_THREAD_ATTRIBUTE_LIST list);

  /**
   * @brief Obtain the current sessions user's primary token with elevated privileges if available.
   * @param elevated Request an elevated token if the user has one.
   * @return User token handle or nullptr on failure (caller must CloseHandle on success).
   */
  HANDLE retrieve_users_token(bool elevated);

  // Impersonate the given user token and invoke the callback while impersonating.
  // Returns an std::error_code describing any failure (empty on success).
  std::error_code impersonate_current_user(HANDLE user_token, std::function<void()> callback);

  /**
   * @brief Override per-user predefined registry keys (HKCU, HKCR) for the given token.
   * @param token Primary user token to use for HKCU/HKCR views, or nullptr to restore defaults.
   * @return true on success.
   */
  bool override_per_user_predefined_keys(HANDLE token);

  /**
   * @brief Check if ViGEm (Virtual Gamepad Emulation Bus) driver is installed.
   * @param version_out Optional pointer to receive a best-effort version string if available.
   * @return true if the ViGEmBus driver file is present, false otherwise.
   */
  bool is_vigem_installed(std::string *version_out = nullptr);

  /**
   * @brief Check whether Vibeshine's own virtual gamepad driver is usable.
   * @details Probes the driver's private control interface, so it reports what a stream would
   *          actually get rather than merely whether files are present.
   * @return true when a virtual controller can be created without ViGEmBus.
   */
  bool is_virtual_gamepad_driver_available();

  /**
   * @brief Check whether the Sunshine Vulkan HDR implicit layer is registered for the system.
   * @details Requires enabled DWORD values for the shipped x64 and x86 manifests in their
   *          respective registry views, and both manifest/DLL pairs on disk.
   * @return true if both architectures are registered and their payloads are present.
   */
  bool is_vulkan_hdr_layer_registered();

  /**
   * @brief Register or unregister the Sunshine Vulkan HDR implicit layer (system-wide, HKLM).
   * @details Registering writes the manifest path (shipped under drivers\sunshine\vulkan-layer) into
   *          each architecture's ImplicitLayers registry view; unregistering removes only our
   *          manifest values from both views, including partial or stale registrations.
   *          Requires administrative/SYSTEM rights (best-effort otherwise).
   * @param enabled true to register the layer, false to unregister it.
   * @return true on success (or when already in the desired state), false on failure.
   */
  bool set_vulkan_hdr_layer_enabled(bool enabled);

}  // namespace platf
