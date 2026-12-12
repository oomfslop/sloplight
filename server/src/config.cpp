/**
 * @file src/config.cpp
 * @brief Definitions for the configuration of Sunshine.
 */
// standard includes
#include "managed_app_focus.h"
#include <algorithm>
#include <atomic>
#include <cctype>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <functional>
#include <mutex>
#include <stdexcept>
#include <stop_token>
#include <string_view>
#include <system_error>
#include <thread>
#include <tuple>
#include <unordered_map>
#include <unordered_set>
#include <utility>

// lib includes
#include <boost/algorithm/string.hpp>
#include <nlohmann/json.hpp>

// local includes
#include "amf/amf_lifecycle.h"
#include "config.h"
#include "config_lutris.h"
#include "display_device.h"
#include "display_helper_integration.h"
#include "config_steam.h"
#include "entry_handler.h"
#include "file_handler.h"
#include "globals.h"
#include "host_stats.h"
#include "httpcommon.h"
#include "logging.h"
#include "platform/common.h"
#include "process.h"
#include "process_catalog.h"
#include "rtsp.h"
#include "rust.h"
#include "session_history.h"
#include "state_storage.h"
#include "stream.h"
#include "version_compare.h"

#ifdef __linux__
  #include "platform/linux/private_display.h"
  #include "platform/linux/rtx_hdr_runtime.h"
#endif

#ifdef _WIN32
  #include "platform/windows/hotkey_manager.h"
  #include "platform/windows/misc.h"
  #include "platform/windows/rtx_hdr_runtime.h"

  #include <shellapi.h>
  #include <Windows.h>
#endif

#if !defined(__ANDROID__) && !defined(__APPLE__)
  // For NVENC legacy constants
  #include <ffnvcodec/nvEncodeAPI.h>
#endif

namespace fs = std::filesystem;
using namespace std::literals;

#ifdef _WIN32
namespace VDISPLAY {
  bool is_virtual_display_output(const std::string &output_identifier);
  bool is_virtual_display_selection(const std::string &output_identifier);
  bool has_active_physical_display();
}  // namespace VDISPLAY
#endif

NLOHMANN_JSON_NAMESPACE_BEGIN
template<typename T>
struct adl_serializer<std::optional<T>> {
  static void to_json(json &j, const std::optional<T> &value) {
    j = value ? json(*value) : json(nullptr);
  }

  static void from_json(const json &j, std::optional<T> &value) {
    value = j.is_null() ? std::nullopt : std::optional<T>(j.get<T>());
  }
};

template<typename Rep, typename Period>
struct adl_serializer<std::chrono::duration<Rep, Period>> {
  static void to_json(json &j, const std::chrono::duration<Rep, Period> &value) {
    j = value.count();
  }

  static void from_json(const json &j, std::chrono::duration<Rep, Period> &value) {
    value = std::chrono::duration<Rep, Period>(j.get<Rep>());
  }
};

template<std::size_t N>
struct adl_serializer<std::bitset<N>> {
  static void to_json(json &j, const std::bitset<N> &value) {
    j = value.to_ullong();
  }

  static void from_json(const json &j, std::bitset<N> &value) {
    value = std::bitset<N>(j.get<unsigned long long>());
  }
};
NLOHMANN_JSON_NAMESPACE_END

namespace nvenc {
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(nvenc_config, quality_preset, vbv_percentage_increase, adaptive_quantization, split_encode_mode, two_pass, h264_cavlc)
}  // namespace nvenc

namespace managed_app_focus {
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(policy, attempts, timeout_secs, exit_on_first)
}  // namespace managed_app_focus

namespace config {
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(decltype(video_t::sw), sw_preset, sw_tune, svtav1_preset)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(decltype(video_t::qsv), qsv_preset, qsv_cavlc, qsv_slow_hevc)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(decltype(video_t::amd), amd_usage_h264, amd_usage_hevc, amd_usage_av1, amd_rc_h264, amd_rc_hevc, amd_rc_av1, amd_qvbr_quality_level, amd_enforce_hrd, amd_quality_h264, amd_quality_hevc, amd_quality_av1, amd_preanalysis, amd_vbaq, amd_coder, amd_ltr_frames, amd_input_queue_size, amd_smart_access_video, amd_lowlatency_mode, amd_high_motion_quality_boost, amd_av1_screen_content, amd_av1_latency_mode, amd_av1_tiles)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(decltype(video_t::vt), vt_allow_sw, vt_require_sw, vt_realtime, vt_coder)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(decltype(video_t::vaapi), strict_rc_buffer)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(decltype(video_t::vk), tune, rc_mode)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(video_t::rtx_hdr_t, enabled, force_sdr, sdr_brightness, contrast, saturation, middle_gray, peak_brightness)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(video_t::dd_t::workarounds_t, dummy_plug_hdr10)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(video_t::dd_t::mode_remapping_entry_t, requested_resolution, requested_fps, final_resolution, final_refresh_rate)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(video_t::dd_t::mode_remapping_t, mixed, resolution_only, refresh_rate_only)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(video_t::dd_t, configuration_option, resolution_option, manual_resolution, refresh_rate_option, manual_refresh_rate, hdr_option, hdr_request_override, config_revert_delay, remove_virtual_display_after_restore, config_revert_on_disconnect, paused_virtual_display_timeout_secs, always_restore_from_golden, snapshot_restore_hotkey, snapshot_restore_hotkey_modifiers, end_stream_hotkey, end_stream_hotkey_modifiers, use_sunshine_virtual_display_driver, activate_virtual_display, virtual_display_scale_percent, virtual_display_permanent_count, virtual_display_permanent_count_configured, virtual_display_outputs, snapshot_exclude_devices, mode_remapping, wa, vulkan_hdr_layer, wayland_hdr_compatibility)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(video_t, qp, hevc_mode, av1_mode, pyrowave, min_threads, sw, nv, nv_realtime_hags, nv_opengl_vulkan_on_dxgi, nv_sunshine_high_power_mode, qsv, amd, vt, vaapi, vk, rtx_hdr, capture, encoder, adapter_name, adapter_pnp_id, output_name, virtual_display_mode, virtual_display_layout, virtual_display_max_clients, remote_monitor_mute_audio, remote_monitor_disconnect_on_stream_end, remote_monitor_disconnect_on_client_disconnect, remote_monitor_terminate_on_first_request, remote_monitor_confirm_app_replacement, dd, max_bitrate, minimum_fps_target, capture_immediate, wgc_pacing_smoothing, wgc_direct_encoder_input)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(audio_t, sink, virtual_sink, stream, install_steam_drivers, sink_capture_only, format, high_quality_audio)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(stream_t, ping_timeout, file_apps, fec_percentage, video_max_batch_size_kb, pacing_batch_demand_limit, host_adaptive_pacing, pyrowave_critical_fec_percentage, lan_encryption_mode, wan_encryption_mode)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(nvhttp_t, origin_web_ui_allowed, pkey, cert, sunshine_name, file_state, vibeshine_file_state, external_ip)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(input_t, keybindings, guide_button_key, guide_button_controller, back_button_timeout, key_repeat_delay, key_repeat_period, gamepad, ds4_back_as_touchpad_click, motion_as_ds4, touchpad_as_ds4, ds5_inputtino_randomize_mac, proton_dualsense_compatibility, dualsense_haptics_gain, keyboard, mouse, keyboard_mouse_backend, controller, always_send_scancodes, high_resolution_scrolling, native_pen_touch)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(frame_limiter_t, enable, provider, fps_limit_millihz, mangohud_preset, mangohud_always_show_graph, mangohud_limiter_method, disable_vsync, virtual_display_capture_mode)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(rtss_t, install_path, frame_limit_type, allow_virtual_display_override)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(lossless_scaling_t, exe_path, legacy_auto_detect)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(prep_cmd_t, do_cmd, undo_cmd, elevated)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(sunshine_t, locale, min_log_level, flags, credentials_file, port, address_family, bind_address, log_file, system_tray, prep_cmds, session_token_ttl, remember_me_refresh_token_ttl, session_history_enabled, session_history_ttl_days, session_history_db_size_limit_mb, csrf_allowed_origins, hardware_metrics, hardware_metrics_interval, realtime_stats_enabled, realtime_stats_poll_interval_ms)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(id_name_t, id, name)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(steam_t, enabled, auto_sync, sync_all_installed, recent_games, recent_max_age_days, autosync_remove_uninstalled, include_tools, exclude_games, exclude_games_meta)
  NLOHMANN_DEFINE_TYPE_NON_INTRUSIVE(lutris_t, enabled, auto_sync, autosync_remove_uninstalled, include_steam, exclude_games, exclude_games_meta)

  namespace {
    void update_base_session_input_config_snapshot(const std::unordered_map<std::string, std::string> &vars);
    void update_base_adapter_config_snapshot(
      const std::unordered_map<std::string, std::string> &vars
    );
  }

  namespace nv {
    constexpr std::string_view split_encode_key = "nvenc_split_encode"sv;
    constexpr std::string_view legacy_split_encode_key = "nvenc_force_split_encode"sv;

    std::string normalize_split_encode_key(std::string key) {
      if (key == legacy_split_encode_key) {
        return std::string(split_encode_key);
      }
      return key;
    }
  }  // namespace nv

  video_t video;
  audio_t audio;
  stream_t stream;
  nvhttp_t nvhttp;
  input_t input;
  frame_limiter_t frame_limiter;
  rtss_t rtss;
  lossless_scaling_t lossless_scaling;
  sunshine_t sunshine;

  namespace {
    // Only completed applies publish this setting; the control thread never
    // reads the mutable/reset-in-progress configuration objects.
    std::atomic<std::uint32_t> g_control_peer_timeout_ms {0};

    hardware_metrics_config_t g_hardware_metrics_config;

    std::unordered_map<std::string, std::string> command_line_overrides;
  }  // namespace

  std::chrono::milliseconds get_control_peer_timeout() {
    return std::chrono::milliseconds {g_control_peer_timeout_ms.load(std::memory_order_acquire)};
  }

  hardware_metrics_settings_t get_hardware_metrics_settings() {
    return g_hardware_metrics_config.snapshot();
  }

  std::unordered_map<std::string, std::string> parse_config(const std::string_view &file_content) {
    std::string vars;
    rust_config_parse(reinterpret_cast<const std::uint8_t *>(file_content.data()), file_content.size(), &vars, rust_write_string);
    return nlohmann::json::parse(vars).get<std::unordered_map<std::string, std::string>>();
  }

  void apply_config(std::unordered_map<std::string, std::string> &&vars) {
    const auto default_apps = platf::appdata().string() + "/apps.json";
#ifndef __ANDROID__
    // TODO: Android can possibly support this
    if (!fs::exists(default_apps)) {
      fs::copy_file(SUNSHINE_ASSETS_DIR "/apps.json", default_apps);
    }
#endif

    nlohmann::json gamepads = nlohmann::json::array();
    for (const auto &gamepad : platf::supported_gamepads(nullptr)) {
      gamepads.push_back(gamepad.name);
    }
    const nlohmann::json context {
      {"vars", vars},
      {"nvhttp", nvhttp},
      {"appdata", platf::appdata().string()},
      {"host_name", platf::get_host_name()},
#ifdef SUNSHINE_BUILD_STEAMOS
      {"default_gamepad", "xone"},
#else
      {"default_gamepad", gamepads.front()},
#endif
      {"gamepads", gamepads},
      {"min_log_level", version_compare::is_prerelease_channel(PROJECT_VERSION) ? 1 : 2},
    };
    std::string output;
    if (const auto error = rust_config_resolve(context.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace).c_str(), &output, rust_write_string)) {
      throw std::runtime_error(error);
    }
    const auto snapshot = nlohmann::json::parse(output);
    snapshot.at("video").get_to(video);
    snapshot.at("audio").get_to(audio);
    snapshot.at("stream").get_to(stream);
    snapshot.at("nvhttp").get_to(nvhttp);
    snapshot.at("input").get_to(input);
    snapshot.at("frame_limiter").get_to(frame_limiter);
    snapshot.at("rtss").get_to(rtss);
    snapshot.at("lossless_scaling").get_to(lossless_scaling);
    snapshot.at("sunshine").get_to(sunshine);
    snapshot.at("app_focus").get_to(managed_app_focus::settings);

    if (!snapshot.at("virtual_display_mode_configured").get<bool>()) {
#ifdef _WIN32
      // The virtual-display pipeline is built around Windows 11 capture features (WGC
      // frame-generation capture at 4x refresh), so unconfigured Windows 10 hosts stay on
      // the physical display; an explicit config value always wins.
      if (!platf::is_windows_11_or_later()) {
        video.virtual_display_mode = video_t::virtual_display_mode_e::disabled;
      }
#elif defined(__linux__)
      // Preserve upgrades on hosts that have not installed/provisioned a private
      // connector yet. An explicit mode or connector list remains authoritative.
      if (!platf::linux_private_display::kernel_pool_available()) {
        video.virtual_display_mode = video_t::virtual_display_mode_e::disabled;
      }
#endif
    }

#if !defined(__ANDROID__) && !defined(__APPLE__)
    video.nv_legacy.preset = video.nv.quality_preset + 11;
    video.nv_legacy.multipass = video.nv.two_pass == nvenc::nvenc_two_pass::quarter_resolution ? NV_ENC_TWO_PASS_QUARTER_RESOLUTION :
                                video.nv.two_pass == nvenc::nvenc_two_pass::full_resolution    ? NV_ENC_TWO_PASS_FULL_RESOLUTION :
                                                                                                 NV_ENC_MULTI_PASS_DISABLED;
    video.nv_legacy.h264_coder = video.nv.h264_cavlc ? NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC : NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
    video.nv_legacy.aq = video.nv.adaptive_quantization;
    video.nv_legacy.vbv_percentage_increase = video.nv.vbv_percentage_increase;
    video.nv_legacy.split_encode_mode = video.nv.split_encode_mode == nvenc::split_encode_mode::enabled ? NV_ENC_SPLIT_AUTO_FORCED_MODE :
                                        video.nv.split_encode_mode == nvenc::split_encode_mode::disabled ? NV_ENC_SPLIT_DISABLE_MODE :
                                                                                                          NV_ENC_SPLIT_AUTO_MODE;
#endif

    http::refresh_origin_acl();

#ifndef __ANDROID__
    // TODO: Android can possibly support this
    if (!fs::exists(stream.file_apps.c_str())) {
      fs::copy_file(SUNSHINE_ASSETS_DIR "/apps.json", stream.file_apps);
      fs::permissions(
        stream.file_apps,
        fs::perms::owner_read | fs::perms::owner_write,
        fs::perm_options::add
      );
    }
#endif

    snapshot.at("steam").get_to(steam);
    config::apply_steam();
#ifdef __linux__
    snapshot.at("lutris").get_to(lutris);
    config::apply_lutris();
#endif

#ifdef _WIN32
    platf::hotkey::update_end_stream_hotkey(
      video.dd.end_stream_hotkey,
      video.dd.end_stream_hotkey_modifiers
    );
    platf::hotkey::update_restore_hotkey(
      video.dd.snapshot_restore_hotkey,
      video.dd.snapshot_restore_hotkey_modifiers
    );
#endif

    // Publish the completed timeout after configuration parsing and side effects succeed.
    // A pending CONNECT can keep using the last completed policy during apply.
    g_control_peer_timeout_ms.store(snapshot.at("control_peer_timeout").get<std::uint32_t>(), std::memory_order_release);

    // Publish only after parsing and apply_config side effects succeed. Reset
    // and failed applies leave the preceding completed settings visible.
    g_hardware_metrics_config.publish({sunshine.hardware_metrics, sunshine.hardware_metrics_interval});
#ifdef __linux__
    platf::rtx_hdr::notify_live_settings_changed();
#endif
  }

  int parse(int argc, char *argv[]) {
    std::unordered_map<std::string, std::string> cmd_vars;
#ifdef _WIN32
    bool shortcut_launch = false;
    bool service_admin_launch = false;
#endif
    sunshine.config_file = (platf::appdata() /
#ifdef __linux__
                            "vibeshine.conf"
#else
                            "sunshine.conf"
#endif
                            ).string();

    for (auto x = 1; x < argc; ++x) {
      auto line = argv[x];

      if (line == "--help"sv) {
        logging::print_help(*argv);
        return 1;
      }
#ifdef _WIN32
      else if (line == "--shortcut"sv) {
        shortcut_launch = true;
      } else if (line == "--shortcut-admin"sv) {
        service_admin_launch = true;
      }
#endif
      else if (*line == '-') {
        if (*(line + 1) == '-') {
          sunshine.cmd.name = line + 2;
          sunshine.cmd.argc = argc - x - 1;
          sunshine.cmd.argv = argv + x + 1;

          break;
        }
        // Applying the configuration resets these flags, so they are only validated.
        bool unrecognized = false;
        for (const char flag : std::string_view {line + 1}) {
          if (std::string_view {"012p"}.find(flag) == std::string_view::npos) {
            BOOST_LOG(warning) << "config: Unrecognized flag: ["sv << flag << ']' << std::endl;
            unrecognized = true;
          }
        }
        if (unrecognized) {
          logging::print_help(*argv);
          return -1;
        }
      } else if (std::strchr(line, '=') == nullptr) {
        sunshine.config_file = line;
      } else {
        const auto vars = parse_config(line);
        if (vars.empty()) {
          logging::print_help(*argv);
          return -1;
        }
        for (const auto &[name, value] : vars) {
          cmd_vars.insert_or_assign(name, value);
        }
      }
    }

    bool config_loaded = false;
    try {
      // Create appdata folder if it does not exist
      file_handler::make_directory(platf::appdata().string());

      // Create empty config file if it does not exist
      if (!fs::exists(sunshine.config_file)) {
        std::ofstream {sunshine.config_file};
      }

      // Read config file
      auto vars = parse_config(file_handler::read_file(sunshine.config_file.c_str()));

      command_line_overrides = cmd_vars;

      merge_config_overrides(vars, cmd_vars);
      update_base_adapter_config_snapshot(vars);
      update_base_session_input_config_snapshot(vars);

      // Apply the config. Note: This will try to create any paths
      // referenced in the config, so we may receive exceptions if
      // the path is incorrect or inaccessible.
      apply_config(std::move(vars));
      config_loaded = true;

      // Persist snapshot exclusion devices to vibeshine_state.json on startup so the display
      // helper can read them directly without depending on IPC from Sunshine.
      statefile::save_snapshot_exclude_devices(video.dd.snapshot_exclude_devices);
      // Persist the resolved config (including custom files and command-line overrides)
      // so recovery at next logon does not require a live host/IPC connection.
      statefile::save_display_restore_preference(video.dd.always_restore_from_golden);
    } catch (const std::exception &err) {
      BOOST_LOG(fatal) << "Failed to apply config: "sv << err.what();
    }

#ifdef _WIN32
    // UCRT64 raises an access denied exception if launching from the shortcut
    // as non-admin and the config folder is not yet present; we can defer
    // so that service instance will do the work instead.

    if (!config_loaded && !shortcut_launch) {
      BOOST_LOG(fatal) << "To relaunch Sunshine successfully, use the shortcut in the Start Menu. Do not run Sunshine.exe manually."sv;
      std::this_thread::sleep_for(10s);
#else
    if (!config_loaded) {
#endif
      return -1;
    }

#ifdef _WIN32
    // We have to wait until the config is loaded to handle these launches,
    // because we need to have the correct base port loaded in our config.
    // Exception: UCRT64 shortcut_launch instances may have no config loaded due to
    // insufficient permissions to create folder; port defaults will be acceptable.
    if (service_admin_launch) {
      // This is a relaunch as admin to start the service
      service_ctrl::start_service();

      // Always return 1 to ensure Sunshine doesn't start normally
      return 1;
    }
    if (shortcut_launch) {
      if (!service_ctrl::is_service_running()) {
        // If the service isn't running, relaunch ourselves as admin to start it
        WCHAR executable[MAX_PATH];
        GetModuleFileNameW(nullptr, executable, ARRAYSIZE(executable));

        SHELLEXECUTEINFOW shell_exec_info {};
        shell_exec_info.cbSize = sizeof(shell_exec_info);
        shell_exec_info.fMask = SEE_MASK_NOASYNC | SEE_MASK_NO_CONSOLE | SEE_MASK_NOCLOSEPROCESS;
        shell_exec_info.lpVerb = L"runas";
        shell_exec_info.lpFile = executable;
        shell_exec_info.lpParameters = L"--shortcut-admin";
        shell_exec_info.nShow = SW_NORMAL;
        if (!ShellExecuteExW(&shell_exec_info)) {
          auto winerr = GetLastError();
          BOOST_LOG(error) << "Failed executing shell command: " << winerr << std::endl;
          return 1;
        }

        // Wait for the elevated process to finish starting the service
        WaitForSingleObject(shell_exec_info.hProcess, INFINITE);
        CloseHandle(shell_exec_info.hProcess);

        // Wait for the UI to be ready for connections
        service_ctrl::wait_for_ui_ready();
      }

      // Launch the web UI
      launch_ui();

      // Always return 1 to ensure Sunshine doesn't start normally
      return 1;
    }
#endif

    return 0;
  }

  // Hot-reload manager
  namespace {
    std::atomic<bool> g_deferred_reload {false};
    std::mutex g_apply_mutex;  // serialize apply_config_now()
    std::shared_mutex g_apply_gate;  // writers=apply; readers=session start/resume
    std::shared_mutex g_output_override_mutex;
    std::optional<std::string> g_runtime_output_name_override;
    std::uint64_t g_next_runtime_output_override_lease {0};
    std::uint64_t g_runtime_output_override_lease {0};
#ifdef _WIN32
    std::optional<std::string> g_deferred_virtual_output_name_override;
    std::uint64_t g_deferred_virtual_output_override_lease {0};
#endif

    // Runtime config override map applied on top of config file values (not persisted).
    // Used for per-application overrides so we can keep the effective config consistent
    // across hot-apply and deferred reloads while an app is running.
    std::mutex g_runtime_overrides_mutex;
    std::unordered_map<std::string, std::string> g_runtime_config_overrides;

    std::mutex g_session_input_config_mutex;
    std::unordered_map<std::string, std::string> g_base_guide_button_vars;

    void update_base_session_input_config_snapshot(const std::unordered_map<std::string, std::string> &vars) {
      std::lock_guard<std::mutex> lock(g_session_input_config_mutex);
      g_base_guide_button_vars.clear();
      for (const auto key : {"guide_button_key", "guide_button_controller"}) {
        if (const auto it = vars.find(key); it != vars.end()) {
          g_base_guide_button_vars.emplace(*it);
        }
      }
    }

    struct adapter_config_pair_t {
      std::string name;
      std::string pnp_id;
    };

    // Keep the global/base pair and the exact pair captured by the first active
    // stream independent from the mutable runtime override map. Application
    // termination may clear that map while an RTSP session is still draining,
    // but a shared-session compatibility decision must continue to compare
    // against the adapter that owns the active capture.
    std::mutex g_adapter_config_snapshot_mutex;
    adapter_config_pair_t g_base_adapter_config;
    adapter_config_pair_t g_active_adapter_config;
    bool g_base_adapter_config_valid = false;
    bool g_active_adapter_config_valid = false;

    adapter_config_pair_t adapter_config_from_vars(
      const std::unordered_map<std::string, std::string> &vars
    ) {
      adapter_config_pair_t result;
      if (const auto name = vars.find("adapter_name"); name != vars.end()) {
        result.name = name->second;
      }
      if (!result.name.empty()) {
        if (const auto pnp_id = vars.find("adapter_pnp_id"); pnp_id != vars.end()) {
          result.pnp_id = pnp_id->second;
        }
      }
      return result;
    }

    void update_base_adapter_config_snapshot(
      const std::unordered_map<std::string, std::string> &vars
    ) {
      std::lock_guard<std::mutex> lock(g_adapter_config_snapshot_mutex);
      g_base_adapter_config = adapter_config_from_vars(vars);
      g_base_adapter_config_valid = true;
    }

#ifdef _WIN32
    bool is_rtx_hdr_live_key(std::string_view key) {
      return key == "rtx_hdr" ||
             key == "rtx_hdr_sdr_brightness" ||
             key == "rtx_hdr_contrast" ||
             key == "rtx_hdr_saturation" ||
             key == "rtx_hdr_middle_gray" ||
             key == "rtx_hdr_peak_brightness";
    }

    bool rtx_hdr_live_overrides_changed(
      const std::unordered_map<std::string, std::string> &before,
      const std::unordered_map<std::string, std::string> &after
    ) {
      for (const auto key : {"rtx_hdr"sv, "rtx_hdr_sdr_brightness"sv, "rtx_hdr_contrast"sv, "rtx_hdr_saturation"sv, "rtx_hdr_middle_gray"sv, "rtx_hdr_peak_brightness"sv}) {
        const auto before_it = before.find(std::string(key));
        const auto after_it = after.find(std::string(key));
        if (before_it == before.end() && after_it == after.end()) {
          continue;
        }
        if (before_it == before.end() || after_it == after.end() || before_it->second != after_it->second) {
          return true;
        }
      }
      return false;
    }
#endif

    bool is_valid_override_key(const std::string_view key) {
      if (key.empty() || key.size() > 128) {
        return false;
      }
      for (const char c : key) {
        const unsigned char uc = static_cast<unsigned char>(c);
        if (!(std::isalnum(uc) || c == '_')) {
          return false;
        }
      }
      return true;
    }

    bool is_allowed_override_key(const std::string_view key) {
      // Per-app and per-client overrides are intentionally limited to stream/session behavior.
      // Global identity, network, filesystem, updater, launcher-sync, and install-path settings
      // are excluded to avoid softlocks and other surprising side effects.
      static const std::unordered_set<std::string_view> kAllowed = {
        // Input behavior
        "controller",
        "gamepad",
        "ds4_back_as_touchpad_click",
        "motion_as_ds4",
        "touchpad_as_ds4",
        "back_button_timeout",
        "guide_button_key",
        "guide_button_controller",
        "keyboard",
        "key_repeat_delay",
        "key_repeat_frequency",
        "always_send_scancodes",
        "key_rightalt_to_key_win",
        "mouse",
        "high_resolution_scrolling",
        "native_pen_touch",
        "keybindings",
        "ds5_inputtino_randomize_mac",
        "proton_dualsense_compatibility",
        "dualsense_haptics_gain",

        // Stream audio/video and display automation
        "audio_sink",
        "audio_sink_capture_only",
        "virtual_sink",
        "stream_audio",
        "adapter_name",
        "adapter_pnp_id",
        "dd_configuration_option",
        "dd_resolution_option",
        "dd_manual_resolution",
        "dd_refresh_rate_option",
        "dd_manual_refresh_rate",
        "dd_hdr_option",
        "dd_hdr_request_override",
        "dd_config_revert_delay",
        "dd_config_revert_on_disconnect",
        "dd_paused_virtual_display_timeout_secs",
        "dd_always_restore_from_golden",
        "dd_snapshot_exclude_devices",
        "dd_snapshot_restore_hotkey",
        "dd_snapshot_restore_hotkey_modifiers",
        "dd_use_sunshine_virtual_display_driver",
        "dd_activate_virtual_display",
        "dd_virtual_display_scale",
        "dd_virtual_display_permanent_count",
        "virtual_display_outputs",
        "dd_mode_remapping",
        "dd_wa_dummy_plug_hdr10",
        "max_bitrate",
        "minimum_fps_target",
        "capture_immediate",

        // Codec / capture negotiation
        "fec_percentage",
        "video_max_batch_size_kb",
        "pacing_batch_demand_limit",
        "host_adaptive_pacing",
        "pyrowave_critical_fec_percentage",
        "qp",
        "min_threads",
        "hevc_mode",
        "av1_mode",
        "capture",
        "encoder",

        // Frame limiter behavior
        "frame_limiter_enable",
        "frame_limiter_provider",
        "frame_limiter_fps_limit",
        "frame_limiter_auto_virtual_framegen",
        "rtss_frame_limit_type",
        "frame_limiter_disable_vsync",

        // Encoder tuning
        "nvenc_preset",
        "nvenc_twopass",
        "nvenc_spatial_aq",
        "nvenc_split_encode",
        "nvenc_vbv_increase",
        "nvenc_realtime_hags",
        "nvenc_latency_over_power",
        "nvenc_opengl_vulkan_on_dxgi",
        "nvenc_h264_cavlc",
        "qsv_preset",
        "qsv_coder",
        "qsv_slow_hevc",
        "amd_usage",
        "amd_rc",
        "amd_qvbr_quality_level",
        "amd_enforce_hrd",
        "amd_quality",
        "amd_preanalysis",
        "amd_vbaq",
        "amd_coder",
        "amd_ltr_frames",
        "amd_input_queue_size",
        "amd_smart_access_video",
        "amd_lowlatency_mode",
        "amd_high_motion_quality_boost",
        "amd_av1_screen_content",
        "amd_av1_latency_mode",
        "vt_coder",
        "vt_software",
        "vt_realtime",
        "vaapi_strict_rc_buffer",
        "vk_tune",
        "vk_rc_mode",
        "rtx_hdr",
        "rtx_hdr_force_sdr",
        "rtx_hdr_sdr_brightness",
        "rtx_hdr_contrast",
        "rtx_hdr_saturation",
        "rtx_hdr_middle_gray",
        "rtx_hdr_peak_brightness",
        "sw_preset",
        "sw_tune",
      };

      return kAllowed.contains(key);
    }

    std::unordered_map<std::string, std::string> runtime_overrides_snapshot() {
      std::scoped_lock lk(g_runtime_overrides_mutex);
      return g_runtime_config_overrides;
    }

    bool has_active_stream_sessions() {
      // This runs while apply_config_now() owns the configuration write gate,
      // so it must remain side-effect-free and must not take the lifecycle gate
      // (stream startup takes lifecycle before the config read gate).
      return rtsp_stream::has_pending_launch_or_startup() ||
             rtsp_stream::session_count_no_cleanup() > 0 ||
             stream::session::running_sessions.load(std::memory_order_acquire) != 0 ||
             stream::session::teardown_sessions.load(std::memory_order_acquire) != 0;
    }

#ifdef _WIN32
    bool is_virtual_output_override(const std::optional<std::string> &output_name) {
      if (!output_name || output_name->empty()) {
        return false;
      }
      if (VDISPLAY::is_virtual_display_selection(*output_name)) {
        return true;
      }
      return VDISPLAY::is_virtual_display_output(*output_name);
    }

    struct deferred_virtual_output_reapply_worker_t {
      // `worker` is declared last so its destructor requests stop and joins
      // while the mutex/condition variable it uses are still alive.
      std::mutex mutex;
      std::condition_variable wake;
      bool shutdown_requested {false};
      std::jthread worker;

      ~deferred_virtual_output_reapply_worker_t() {
        {
          std::lock_guard<std::mutex> lock(mutex);
          shutdown_requested = true;
          if (worker.joinable()) {
            worker.request_stop();
          }
        }
        wake.notify_all();
        if (worker.joinable() && worker.get_id() != std::this_thread::get_id()) {
          worker.join();
        }
      }
    };

    deferred_virtual_output_reapply_worker_t &deferred_virtual_output_reapply_worker() {
      // Function-local lifetime ensures that the fallback destructor runs
      // before configuration globals initialized during startup.
      static deferred_virtual_output_reapply_worker_t worker;
      return worker;
    }

    bool deferred_virtual_output_reapply_should_stop(
      deferred_virtual_output_reapply_worker_t &worker,
      std::stop_token stop_token
    ) {
      if (stop_token.stop_requested()) {
        return true;
      }
      std::lock_guard<std::mutex> lock(worker.mutex);
      return worker.shutdown_requested;
    }

    bool wait_for_deferred_virtual_output_reapply(
      deferred_virtual_output_reapply_worker_t &worker,
      std::stop_token stop_token,
      std::chrono::steady_clock::duration delay
    ) {
      std::unique_lock<std::mutex> lock(worker.mutex);
      worker.wake.wait_for(lock, delay, [&] {
        return worker.shutdown_requested || stop_token.stop_requested();
      });
      return worker.shutdown_requested || stop_token.stop_requested();
    }

    void run_deferred_virtual_output_reapply_worker(
      deferred_virtual_output_reapply_worker_t &worker,
      std::stop_token stop_token
    ) {
      constexpr auto kPollInterval = std::chrono::milliseconds(250);
      constexpr auto kIdleWakeInterval = std::chrono::hours(24);
      // If we have any deferred display-helper APPLY work (e.g. resolution/HDR/exclusivity),
      // ensure it runs before we force capture to reinit/retarget. Applying can itself cause
      // a capture reinit, so order matters.
      constexpr auto kPendingApplyMaxWait = std::chrono::seconds(8);

      const auto cancelled = [&] {
        return deferred_virtual_output_reapply_should_stop(worker, stop_token);
      };

      while (!cancelled()) {
        try {
          bool has_deferred_output = false;
          {
            std::shared_lock<std::shared_mutex> lock(g_output_override_mutex);
            has_deferred_output = g_deferred_virtual_output_name_override &&
                                  !g_deferred_virtual_output_name_override->empty();
          }

          if (!has_deferred_output) {
            if (wait_for_deferred_virtual_output_reapply(worker, stop_token, kIdleWakeInterval)) {
              return;
            }
            continue;
          }

          if (platf::is_lock_screen_active()) {
            if (wait_for_deferred_virtual_output_reapply(worker, stop_token, kPollInterval)) {
              return;
            }
            continue;
          }

          bool applied = false;
          {
            std::unique_lock<std::shared_mutex> lock(g_output_override_mutex);
            if (!g_deferred_virtual_output_name_override || g_deferred_virtual_output_name_override->empty()) {
              continue;
            }
            if (!platf::is_lock_screen_active()) {
              g_runtime_output_name_override = g_deferred_virtual_output_name_override;
              g_runtime_output_override_lease = g_deferred_virtual_output_override_lease;
              g_deferred_virtual_output_name_override.reset();
              g_deferred_virtual_output_override_lease = 0;
              applied = true;
            }
          }

          if (!applied) {
            continue;
          }

          if (cancelled()) {
            return;
          }
          BOOST_LOG(info) << "Lock screen cleared; applied deferred virtual output override.";

          // Ensure any queued helper APPLY runs before we request capture reinit, otherwise
          // we can retarget capture first and then deadlock when APPLY triggers a reinit.
          if (display_helper_integration::has_pending_apply()) {
            const auto deadline = std::chrono::steady_clock::now() + kPendingApplyMaxWait;
            while (!cancelled() && display_helper_integration::has_pending_apply() &&
                   std::chrono::steady_clock::now() < deadline) {
              (void) display_helper_integration::apply_pending_if_ready(cancelled);
              if (wait_for_deferred_virtual_output_reapply(worker, stop_token, kPollInterval)) {
                return;
              }
            }
            if (!cancelled() && display_helper_integration::has_pending_apply()) {
              BOOST_LOG(warning) << "Deferred virtual output override applied, but deferred display-helper APPLY is still pending; proceeding with capture retarget.";
            }
          }

          if (cancelled()) {
            return;
          }
          if (mail::man) {
            // -1 means "reinit only; keep display selection logic intact".
            mail::man->event<int>(mail::switch_display)->raise(-1);
            BOOST_LOG(info) << "Requested capture reinit after deferred virtual output override reapply.";
          }
        } catch (const std::exception &e) {
          BOOST_LOG(error) << "Deferred virtual output reapply worker failed: " << e.what();
          if (wait_for_deferred_virtual_output_reapply(worker, stop_token, kPollInterval)) {
            return;
          }
        } catch (...) {
          BOOST_LOG(error) << "Deferred virtual output reapply worker failed with an unknown exception.";
          if (wait_for_deferred_virtual_output_reapply(worker, stop_token, kPollInterval)) {
            return;
          }
        }
      }
    }

    void schedule_deferred_virtual_output_reapply() {
      auto &worker = deferred_virtual_output_reapply_worker();
      {
        std::lock_guard<std::mutex> lock(worker.mutex);
        if (worker.shutdown_requested) {
          return;
        }
        if (!worker.worker.joinable()) {
          try {
            worker.worker = std::jthread([&worker](std::stop_token stop_token) {
              run_deferred_virtual_output_reapply_worker(worker, stop_token);
            });
          } catch (const std::system_error &e) {
            BOOST_LOG(error) << "Unable to create deferred virtual output reapply worker: " << e.what();
            return;
          }
        }
      }
      worker.wake.notify_all();
    }
#endif

    std::uint64_t set_runtime_output_name_override_impl(std::optional<std::string> output_name) {
#ifdef _WIN32
      bool should_schedule_deferred_reapply = false;
#endif
      std::uint64_t lease = 0;

      std::unique_lock<std::shared_mutex> lock(g_output_override_mutex);
      // Increment for every publication or clear. A recovery rollback can
      // therefore clear only the exact override it published, even if a
      // newer session selects the same device id.
      lease = ++g_next_runtime_output_override_lease;
      if (!output_name) {
        g_runtime_output_name_override.reset();
        g_runtime_output_override_lease = 0;
#ifdef _WIN32
        g_deferred_virtual_output_name_override.reset();
        g_deferred_virtual_output_override_lease = 0;
#endif
        return lease;
      }

#ifdef _WIN32
      // Lock screen can black out external outputs. Defer virtual override only when we
      // have a usable physical fallback; otherwise keep virtual to avoid capture loss.
      if (is_virtual_output_override(output_name) &&
          platf::is_lock_screen_active() &&
          VDISPLAY::has_active_physical_display()) {
        if (!g_deferred_virtual_output_name_override || *g_deferred_virtual_output_name_override != *output_name) {
          BOOST_LOG(info) << "Lock screen active; deferring virtual output override until unlock.";
        }
        g_deferred_virtual_output_name_override = std::move(output_name);
        g_deferred_virtual_output_override_lease = lease;
        g_runtime_output_name_override.reset();
        g_runtime_output_override_lease = 0;
        should_schedule_deferred_reapply = true;
      } else {
        g_runtime_output_name_override = std::move(output_name);
        g_runtime_output_override_lease = lease;
        g_deferred_virtual_output_name_override.reset();
        g_deferred_virtual_output_override_lease = 0;
      }
#else
      g_runtime_output_name_override = std::move(output_name);
      g_runtime_output_override_lease = lease;
#endif

#ifdef _WIN32
      lock.unlock();
      if (should_schedule_deferred_reapply) {
        schedule_deferred_virtual_output_reapply();
      }
#endif
      return lease;
    }
  }  // namespace

  // Acquire a shared lock while preparing/starting sessions.
  std::shared_lock<std::shared_mutex> acquire_apply_read_gate() {
    return std::shared_lock<std::shared_mutex>(g_apply_gate);
  }

  std::shared_mutex &apply_gate_mutex() {
    return g_apply_gate;
  }

  void record_active_adapter_config() {
    // Session start/resume calls this while holding acquire_apply_read_gate(),
    // so video's two strings are copied from one effective config generation.
    std::lock_guard<std::mutex> lock(g_adapter_config_snapshot_mutex);
    g_active_adapter_config = adapter_config_pair_t {
      .name = video.adapter_name,
      .pnp_id = video.adapter_pnp_id,
    };
    g_active_adapter_config_valid = true;
  }

  void merge_config_overrides(
    std::unordered_map<std::string, std::string> &base,
    const std::unordered_map<std::string, std::string> &overrides
  ) {
    constexpr std::string_view adapter_name_key = "adapter_name";
    constexpr std::string_view adapter_pnp_id_key = "adapter_pnp_id";

    for (const auto &[name, value] : overrides) {
      if (name == adapter_pnp_id_key) {
        continue;
      }
      base.insert_or_assign(
        name,
        name == "encoder" ?
          std::string(amf::lifecycle::canonical_encoder_name(nvenc::canonical_encoder_name(value))) :
          value
      );
    }

    const auto adapter_name = overrides.find(std::string(adapter_name_key));
    if (adapter_name == overrides.end()) {
      // A PnP identity has no independent meaning. In particular, it must not
      // replace the identity paired with an inherited adapter name.
      return;
    }

    if (adapter_name->second.empty()) {
      base.erase(std::string(adapter_pnp_id_key));
      return;
    }

    const auto adapter_pnp_id = overrides.find(std::string(adapter_pnp_id_key));
    if (adapter_pnp_id == overrides.end() || adapter_pnp_id->second.empty()) {
      // Supplying a name alone is an explicit request for the historical
      // first-description-match behavior.
      base.erase(std::string(adapter_pnp_id_key));
      return;
    }

    base.insert_or_assign(std::string(adapter_pnp_id_key), adapter_pnp_id->second);
  }

  ::input::guide_button_config_t guide_button_config_for_session(
    const std::unordered_map<std::string, std::string> &app_overrides,
    const std::unordered_map<std::string, std::string> &client_overrides
  ) {
    std::unordered_map<std::string, std::string> vars;
    {
      std::lock_guard<std::mutex> lock(g_session_input_config_mutex);
      vars = g_base_guide_button_vars;
    }
    for (const auto *layer : {&app_overrides, &client_overrides}) {
      for (const auto key : {"guide_button_key", "guide_button_controller"}) {
        if (const auto it = layer->find(key); it != layer->end()) {
          vars.insert_or_assign(it->first, it->second);
        }
      }
    }
    ::input::guide_button_config_t result;
    for (auto [key, value, maximum] : {std::tuple {"guide_button_key", &result.key, 255}, std::tuple {"guide_button_controller", &result.controller, 15}}) {
      if (const auto it = vars.find(key); it != vars.end()) {
        if (const int parsed = rust_config_parse_int(it->second.c_str()); parsed >= 0 && parsed <= maximum) {
          *value = parsed;
        }
      }
    }
    return result;
  }

  bool adapter_config_overrides_compatible_with_active(
    const std::unordered_map<std::string, std::string> &requested_overrides
  ) {
    std::lock_guard<std::mutex> lock(g_adapter_config_snapshot_mutex);
    if (!g_active_adapter_config_valid || !g_base_adapter_config_valid) {
      return false;
    }

    const auto requested_name = requested_overrides.find("adapter_name");
    adapter_config_pair_t requested_adapter;
    if (requested_name != requested_overrides.end()) {
      requested_adapter.name = requested_name->second;
      if (!requested_adapter.name.empty()) {
        if (const auto requested_pnp_id = requested_overrides.find("adapter_pnp_id");
            requested_pnp_id != requested_overrides.end()) {
          requested_adapter.pnp_id = requested_pnp_id->second;
        }
      }
    } else {
      requested_adapter = g_base_adapter_config;
    }

    return requested_adapter.name == g_active_adapter_config.name &&
           boost::iequals(requested_adapter.pnp_id, g_active_adapter_config.pnp_id);
  }

  void set_runtime_output_name_override(std::optional<std::string> output_name) {
    (void) set_runtime_output_name_override_impl(std::move(output_name));
  }

  runtime_output_override_lease_t set_runtime_output_name_override_with_lease(std::string output_name) {
    return set_runtime_output_name_override_impl(std::move(output_name));
  }

  bool clear_runtime_output_name_override_if_lease(runtime_output_override_lease_t lease) {
    if (lease == 0) {
      return false;
    }

    std::unique_lock<std::shared_mutex> lock(g_output_override_mutex);
    bool cleared = false;
    if (g_runtime_output_override_lease == lease) {
      g_runtime_output_name_override.reset();
      g_runtime_output_override_lease = 0;
      cleared = true;
    }
#ifdef _WIN32
    if (g_deferred_virtual_output_override_lease == lease) {
      g_deferred_virtual_output_name_override.reset();
      g_deferred_virtual_output_override_lease = 0;
      cleared = true;
    }
#endif
    return cleared;
  }

#ifdef _WIN32
  void request_deferred_virtual_output_reapply_shutdown() {
    auto &worker = deferred_virtual_output_reapply_worker();
    {
      std::lock_guard<std::mutex> lock(worker.mutex);
      worker.shutdown_requested = true;
      if (worker.worker.joinable()) {
        worker.worker.request_stop();
      }
    }
    worker.wake.notify_all();
  }

  void join_deferred_virtual_output_reapply_worker() {
    request_deferred_virtual_output_reapply_shutdown();

    auto &worker = deferred_virtual_output_reapply_worker();
    std::jthread worker_to_join;
    {
      std::lock_guard<std::mutex> lock(worker.mutex);
      worker_to_join = std::move(worker.worker);
    }
    if (worker_to_join.joinable()) {
      worker_to_join.join();
    }
  }
#endif

  std::optional<std::string> runtime_output_name_override() {
    std::shared_lock<std::shared_mutex> lock(g_output_override_mutex);
    return g_runtime_output_name_override;
  }

  std::string get_active_output_name() {
    std::shared_lock<std::shared_mutex> lock(g_output_override_mutex);
    if (g_runtime_output_name_override) {
      return *g_runtime_output_name_override;
    }
    return video.output_name;
  }

  void apply_config_now(const display_transition::before_mutation_f &before_display_mutation) {
    // Ensure only one apply runs at a time and block session start/resume while applying.
    std::unique_lock<std::shared_mutex> write_gate(g_apply_gate);
    std::unique_lock<std::mutex> apply_once(g_apply_mutex);
    proc::catalog::config_apply_scope apply_scope;
    try {
      // Capture previous DD configuration state to detect any changes
      const auto prev_dd_config_opt = video.dd.configuration_option;
      const auto prev_dd_resolution_opt = video.dd.resolution_option;
      const auto prev_dd_refresh_rate_opt = video.dd.refresh_rate_option;
      const auto prev_dd_hdr_opt = video.dd.hdr_option;
      const auto prev_dd_hdr_req_override = video.dd.hdr_request_override;
      const auto prev_dd_manual_resolution = video.dd.manual_resolution;
      const auto prev_dd_manual_refresh_rate = video.dd.manual_refresh_rate;
      const auto prev_dd_revert_delay = video.dd.config_revert_delay;
      const auto prev_dd_revert_on_disconnect = video.dd.config_revert_on_disconnect;
      const auto prev_dd_paused_virtual_display_timeout_secs = video.dd.paused_virtual_display_timeout_secs;
      const auto prev_dd_use_sunshine_virtual_display_driver = video.dd.use_sunshine_virtual_display_driver;
      const auto prev_dd_activate_virtual_display = video.dd.activate_virtual_display;
      const auto prev_dd_virtual_display_scale_percent = video.dd.virtual_display_scale_percent;
      const auto prev_dd_virtual_display_permanent_count = video.dd.virtual_display_permanent_count;
      const auto prev_dd_virtual_display_permanent_count_configured = video.dd.virtual_display_permanent_count_configured;
      const auto prev_virtual_display_outputs = video.dd.virtual_display_outputs;
      const auto prev_dd_snapshot_exclude_devices = video.dd.snapshot_exclude_devices;
      const auto prev_dd_dummy_plug = video.dd.wa.dummy_plug_hdr10;
#ifdef _WIN32
      const auto prev_rtx_hdr_enabled = video.rtx_hdr.enabled;
      const auto prev_rtx_hdr_sdr_brightness = video.rtx_hdr.sdr_brightness;
      const auto prev_rtx_hdr_contrast = video.rtx_hdr.contrast;
      const auto prev_rtx_hdr_saturation = video.rtx_hdr.saturation;
      const auto prev_rtx_hdr_middle_gray = video.rtx_hdr.middle_gray;
      const auto prev_rtx_hdr_peak_brightness = video.rtx_hdr.peak_brightness;
#endif
      const auto prev_session_history_enabled = sunshine.session_history_enabled;
      const auto prev_realtime_stats_enabled = sunshine.realtime_stats_enabled;
      const auto prev_realtime_stats_poll_interval_ms = sunshine.realtime_stats_poll_interval_ms;

      auto vars = parse_config(file_handler::read_file(sunshine.config_file.c_str()));
      merge_config_overrides(vars, command_line_overrides);
      update_base_adapter_config_snapshot(vars);
      update_base_session_input_config_snapshot(vars);

      // Apply runtime overrides (per-app) on top of file values so hot-apply and deferred reloads
      // keep the effective config consistent while an app is running.
      const auto runtime_overrides = runtime_overrides_snapshot();
      merge_config_overrides(vars, runtime_overrides);
      // Track old logging params to adjust sinks if needed
      const int old_min_level = sunshine.min_log_level;
      const std::string old_log_file = sunshine.log_file;

      auto install_effective_configuration = [&] {
        apply_config(std::move(vars));
        if (sunshine.session_history_enabled != prev_session_history_enabled && has_active_stream_sessions()) {
          BOOST_LOG(info) << "Hot-apply: deferring session history enablement change until active sessions end.";
          sunshine.session_history_enabled = prev_session_history_enabled;
          g_deferred_reload.store(true, std::memory_order_release);
        }
        if (sunshine.realtime_stats_enabled != prev_realtime_stats_enabled || sunshine.realtime_stats_poll_interval_ms != prev_realtime_stats_poll_interval_ms) {
          host_stats::configuration_changed();
        }
        session_history::reload_settings();

        // If only the log level changed, we can reconfigure sinks in place.
        if (sunshine.min_log_level != old_min_level && sunshine.log_file == old_log_file) {
          logging::reconfigure_min_log_level(sunshine.min_log_level);
          rust_set_log_level(sunshine.min_log_level);
        }

#ifdef _WIN32
        const bool rtx_hdr_live_changed =
          prev_rtx_hdr_enabled != video.rtx_hdr.enabled ||
          prev_rtx_hdr_sdr_brightness != video.rtx_hdr.sdr_brightness ||
          prev_rtx_hdr_contrast != video.rtx_hdr.contrast ||
          prev_rtx_hdr_saturation != video.rtx_hdr.saturation ||
          prev_rtx_hdr_middle_gray != video.rtx_hdr.middle_gray ||
          prev_rtx_hdr_peak_brightness != video.rtx_hdr.peak_brightness;
        if (rtx_hdr_live_changed) {
          platf::rtx_hdr::notify_live_settings_changed();
        }
#endif

        // Persist snapshot exclusion devices to vibeshine_state.json so the display helper
        // can read them directly without depending on IPC from Sunshine.
        // This is done unconditionally to ensure the state file is always up-to-date.
        statefile::save_snapshot_exclude_devices(video.dd.snapshot_exclude_devices);
        // Persist the resolved config (including custom files and command-line overrides)
        // so recovery at next logon does not require a live host/IPC connection.
        statefile::save_display_restore_preference(video.dd.always_restore_from_golden);

        // Check if any DD configuration changed and handle hot-apply when no active sessions
        using dd_cfg_e = config::video_t::dd_t::config_option_e;
        const bool dd_disabled_now = (video.dd.configuration_option == dd_cfg_e::disabled);
        const bool dd_was_enabled = (prev_dd_config_opt != dd_cfg_e::disabled);

        // Detect if any DD settings changed
        const bool dd_config_changed = (prev_dd_config_opt != video.dd.configuration_option) ||
                                       (prev_dd_resolution_opt != video.dd.resolution_option) ||
                                       (prev_dd_refresh_rate_opt != video.dd.refresh_rate_option) ||
                                       (prev_dd_hdr_opt != video.dd.hdr_option) ||
                                       (prev_dd_hdr_req_override != video.dd.hdr_request_override) ||
                                       (prev_dd_manual_resolution != video.dd.manual_resolution) ||
                                       (prev_dd_manual_refresh_rate != video.dd.manual_refresh_rate) ||
                                       (prev_dd_revert_delay != video.dd.config_revert_delay) ||
                                       (prev_dd_revert_on_disconnect != video.dd.config_revert_on_disconnect) ||
                                       (prev_dd_paused_virtual_display_timeout_secs != video.dd.paused_virtual_display_timeout_secs) ||
                                       (prev_dd_use_sunshine_virtual_display_driver != video.dd.use_sunshine_virtual_display_driver) ||
                                       (prev_dd_activate_virtual_display != video.dd.activate_virtual_display) ||
                                       (prev_dd_virtual_display_scale_percent != video.dd.virtual_display_scale_percent) ||
                                       (prev_dd_virtual_display_permanent_count != video.dd.virtual_display_permanent_count) ||
                                       (prev_dd_virtual_display_permanent_count_configured != video.dd.virtual_display_permanent_count_configured) ||
                                       (prev_virtual_display_outputs != video.dd.virtual_display_outputs) ||
                                       (prev_dd_snapshot_exclude_devices != video.dd.snapshot_exclude_devices) ||
                                       (prev_dd_dummy_plug != video.dd.wa.dummy_plug_hdr10);
        return display_transition::state_t {dd_config_changed, runtime_overrides.empty(), dd_was_enabled, dd_disabled_now};
      };
      auto revert_after_configuration = [&](const display_transition::state_t &state) {
        stream::session::cleanup_reservation_t cleanup_reservation;
        BOOST_LOG(info) << "Hot-apply: DD configuration changed with no active sessions; reverting cached display state.";
#ifdef _WIN32
        display_helper_integration::revert(true, false, state.allow_disabled_recovery());
#else
        display_helper_integration::revert();
#endif

        if (state.allow_disabled_recovery()) {
          BOOST_LOG(info) << "Hot-apply: DD configuration changed to disabled.";
        } else if (!state.dd_disabled_now) {
          BOOST_LOG(info) << "Hot-apply: DD configuration updated. New settings will take effect on next stream.";
        }
      };
      display_transition::apply(
        install_effective_configuration,
        [] { return has_active_stream_sessions(); },
        before_display_mutation,
        revert_after_configuration
      );
    } catch (const std::exception &e) {
      BOOST_LOG(warning) << "Hot apply_config_now failed: "sv << e.what();
    }
  }

  void set_runtime_config_overrides(std::unordered_map<std::string, std::string> overrides) {
    std::unordered_map<std::string, std::string> filtered;
    filtered.reserve(overrides.size());

    for (auto &[k, v] : overrides) {
      auto normalized_key = nv::normalize_split_encode_key(std::move(k));
      if (!is_valid_override_key(normalized_key) || !is_allowed_override_key(normalized_key)) {
        continue;
      }
      if (normalized_key == "encoder") {
        v = std::string(nvenc::canonical_encoder_name(v));
        v = std::string(amf::lifecycle::canonical_encoder_name(v));
      }
      filtered.emplace(std::move(normalized_key), std::move(v));
    }

    const auto adapter_name = filtered.find("adapter_name");
    const auto adapter_pnp_id = filtered.find("adapter_pnp_id");
    if (adapter_pnp_id != filtered.end() && adapter_name == filtered.end()) {
      BOOST_LOG(warning) << "Ignoring runtime adapter_pnp_id override without its adapter_name companion.";
      filtered.erase(adapter_pnp_id);
    } else if (adapter_name != filtered.end() && adapter_name->second.empty()) {
      filtered.erase("adapter_pnp_id");
    }

#ifdef _WIN32
    bool rtx_hdr_live_changed = false;
#endif
    {
      std::scoped_lock lk(g_runtime_overrides_mutex);
#ifdef _WIN32
      rtx_hdr_live_changed = rtx_hdr_live_overrides_changed(g_runtime_config_overrides, filtered);
#endif
      g_runtime_config_overrides = std::move(filtered);
    }
#ifdef _WIN32
    if (rtx_hdr_live_changed) {
      platf::rtx_hdr::notify_live_settings_changed();
    }
#endif
  }

  void clear_runtime_config_overrides() {
#ifdef _WIN32
    bool rtx_hdr_live_changed = false;
#endif
    {
      std::scoped_lock lk(g_runtime_overrides_mutex);
#ifdef _WIN32
      rtx_hdr_live_changed = std::ranges::any_of(g_runtime_config_overrides, [](const auto &entry) {
        return is_rtx_hdr_live_key(entry.first);
      });
#endif
      g_runtime_config_overrides.clear();
    }
#ifdef _WIN32
    if (rtx_hdr_live_changed) {
      platf::rtx_hdr::notify_live_settings_changed();
    }
#endif
  }

  std::unordered_map<std::string, std::string> runtime_config_overrides_snapshot() {
    std::scoped_lock lk(g_runtime_overrides_mutex);
    return g_runtime_config_overrides;
  }

  bool has_runtime_config_override(std::string_view key) {
    const auto normalized_key = nv::normalize_split_encode_key(std::string(key));
    if (!is_valid_override_key(normalized_key)) {
      return false;
    }
    std::scoped_lock lk(g_runtime_overrides_mutex);
    return g_runtime_config_overrides.find(normalized_key) != g_runtime_config_overrides.end();
  }

  bool runtime_config_override_enabled(std::string_view key) {
    const auto normalized_key = nv::normalize_split_encode_key(std::string(key));
    if (!is_valid_override_key(normalized_key)) {
      return false;
    }
    std::scoped_lock lk(g_runtime_overrides_mutex);
    const auto it = g_runtime_config_overrides.find(normalized_key);
    if (it == g_runtime_config_overrides.end()) {
      return false;
    }
    return rust_config_parse_bool(it->second.c_str());
  }

  bool has_runtime_config_overrides() {
    std::scoped_lock lk(g_runtime_overrides_mutex);
    return !g_runtime_config_overrides.empty();
  }

  void mark_deferred_reload() {
    g_deferred_reload.store(true, std::memory_order_release);
  }

  void maybe_apply_deferred() {
    // Single-shot winner clears the flag and applies atomically.
    if (!has_active_stream_sessions() && g_deferred_reload.exchange(false, std::memory_order_acq_rel)) {
      apply_config_now();
    }
  }
}  // namespace config
