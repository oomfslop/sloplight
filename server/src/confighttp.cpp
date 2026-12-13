/**
 * @file src/confighttp.cpp
 * @brief The live platform and session state behind the web UI, which Rust serves.
 */
#define BOOST_BIND_GLOBAL_PLACEHOLDERS

// standard includes
#include <cmath>
#include <filesystem>
#include <format>
#include <set>
#include <stdexcept>
#include <unordered_map>

// lib includes
#include <boost/algorithm/string.hpp>
#include <boost/filesystem.hpp>
#include <curl/curl.h>
#include <nlohmann/json.hpp>

// local includes
#include "config.h"
#include "confighttp.h"
#include "display_helper_integration.h"
#include "file_handler.h"
#include "globals.h"
#include "host_stats.h"
#include "httpcommon.h"
#include "logging.h"
#include "network.h"
#include "nvhttp.h"
#include "platform/common.h"
#include "process.h"
#include "remote_display_topology.h"
#include "rtsp.h"
#include "rust.h"
#include "session_history.h"
#include "state_storage.h"
#include "stream.h"
#include "utility.h"
#include "video.h"
#include "web_ui.h"

#ifdef _WIN32
  #include "platform/windows/display_helper_v2/win_scheduled_task_manager.h"
  #include "platform/windows/image_convert.h"
  #include "platform/windows/ipc/misc_utils.h"
  #include "platform/windows/misc.h"
  #include "platform/windows/service_startup.h"
  #include "platform/windows/virtual_display.h"
  #include "platform/windows/virtual_display_cleanup.h"

  #include <KnownFolders.h>
  #include <ShlObj.h>
  #include <windows.h>
#elif defined(__linux__)
  #include "platform/linux/capture_status.h"
  #include "platform/linux/display_backend.h"
  #include "platform/linux/private_display.h"
#endif

using namespace std::literals;

namespace confighttp {
  std::recursive_mutex &apps_file_mutex() {
    static std::recursive_mutex mutex;
    return mutex;
  }

  void refresh_client_apps_cache(const nlohmann::json &file_tree) {
    std::string error;
    if (!rust_apps_save(file_tree.dump().c_str(), &error, rust_write_string)) {
      throw std::invalid_argument(error);
    }
  }

  std::string get_web_ui_url(std::string_view path) {
    const auto address_family = net::af_from_enum_string(config::sunshine.address_family);
    const auto host = policy::get_web_ui_host_for_local_open(config::sunshine.bind_address, address_family == net::IPV4);
    return policy::make_web_ui_url(host, net::map_port(PORT_HTTPS), path);
  }

  namespace {
    void pass_string(void *context, rust_write_bytes_t write, std::string_view value) {
      write(context, reinterpret_cast<const std::uint8_t *>(value.data()), value.size());
    }

    // Passes the query's JSON, or on failure its message and returns false
    template<nlohmann::json (*Query)(const std::string &input)>
    bool run(rust_str_t input, void *context, rust_write_bytes_t write) {
      try {
        pass_string(context, write, Query({input.data, input.length}).dump());
        return true;
      } catch (const std::exception &e) {
        pass_string(context, write, e.what());
      } catch (...) {
        pass_string(context, write, "Internal server error");
      }
      return false;
    }

    double round_to(double value, double factor) {
      return std::round(value * factor) / factor;
    }

    nlohmann::json get_metadata(const std::string &) {
      nlohmann::json output;
      // UI status reads must never start a capture or probe an encoder.
      bool probe_complete = false;
      const auto encoder_caps = video::advertised_encoder_capabilities(false, &probe_complete);
      output["encoder_status"] = {
        {"state", probe_complete ? "ready" : video::has_attempted_encoder_probe() ? "failed" : "unknown"},
        {"h264", probe_complete},
        {"hevc", probe_complete && encoder_caps.hevc_mode >= 2},
        {"av1", probe_complete && encoder_caps.av1_mode >= 2},
      };
#if defined(__linux__)
  #ifdef SUNSHINE_ENABLE_NV_TRUEHDR
      output["rtx_hdr_supported"] = true;
  #else
      output["rtx_hdr_supported"] = false;
  #endif
      const bool managed_active = platf::linux_capture_status::managed_event_capture_active();
      output["capture_status"] = {
        {"configured_backend", config::video.capture},
        {"observed_backend", managed_active ? "kms" : "unknown"},
        {"managed_event_driven", managed_active},
        {"virtual_display_configured", config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled},
      };
      const auto display_capabilities = platf::linux_display::backend().capabilities();
      const bool virtual_capable = display_capabilities.independent_outputs;
      const bool virtual_ready = display_capabilities.independent_outputs_ready;
      output["virtual_display"] = {
        {"capable", virtual_capable},
        {"ready", virtual_ready},
        {"reason", virtual_ready ? "" : virtual_capable ? "session_or_output_unavailable" : "driver_or_outputs_unavailable"},
        {"backend", display_capabilities.backend_name},
        {"modes", {"per_client", "shared"}},
        {"layouts", {"exclusive", "extended", "extended_primary", "extended_isolated", "extended_primary_isolated"}},
        {"display_enumeration", true},
        {"dynamic_modes", true},
        {"hdr", "per_output"},
        {"scale", true},
        {"reset_persistence", true},
      };
#elif defined(_WIN32)
      const auto driver_snapshot = proc::vDisplayDriverStatusSnapshot();
      const auto driver_status = driver_snapshot.status;
      const auto driver_status_name = [](const VDISPLAY::DRIVER_STATUS status) {
        switch (status) {
          case VDISPLAY::DRIVER_STATUS::OK:
            return "ready";
          case VDISPLAY::DRIVER_STATUS::FAILED:
            return "failed";
          case VDISPLAY::DRIVER_STATUS::VERSION_INCOMPATIBLE:
            return "version_incompatible";
          case VDISPLAY::DRIVER_STATUS::WATCHDOG_FAILED:
            return "watchdog_failed";
          case VDISPLAY::DRIVER_STATUS::UNKNOWN:
          default:
            return "unknown";
        }
      };
      nlohmann::json driver_metadata = {
        {"configured", config::video.dd.use_sunshine_virtual_display_driver ? "vibeshine" : "sudovda"},
        {"status", driver_status_name(driver_status)},
        {"status_code", static_cast<int>(driver_status)},
        {"active", nullptr},
      };
      if (driver_snapshot.selection == VDISPLAY::DRIVER_SELECTION::VIBESHINE) {
        driver_metadata["active"] = "vibeshine";
      } else if (driver_snapshot.selection == VDISPLAY::DRIVER_SELECTION::SUDOVDA) {
        driver_metadata["active"] = "sudovda";
      }
      output["virtual_display_driver"] = std::move(driver_metadata);
      try {
        const auto gpus = platf::enumerate_gpus();
        if (!gpus.empty()) {
          nlohmann::json gpu_array = nlohmann::json::array();
          bool has_nvidia = false;
          bool has_amd = false;
          bool has_intel = false;
          for (const auto &gpu : gpus) {
            gpu_array.push_back({
              {"description", gpu.description},
              {"pnp_id", gpu.pnp_id},
              {"vendor_id", gpu.vendor_id},
              {"device_id", gpu.device_id},
              {"dedicated_video_memory", gpu.dedicated_video_memory},
            });
            has_nvidia |= gpu.vendor_id == 0x10DE;
            has_amd |= gpu.vendor_id == 0x1002 || gpu.vendor_id == 0x1022;
            has_intel |= gpu.vendor_id == 0x8086;
          }
          output["gpus"] = std::move(gpu_array);
          output["has_nvidia_gpu"] = has_nvidia;
          output["has_amd_gpu"] = has_amd;
          output["has_intel_gpu"] = has_intel;
        }

        const auto version = platf::query_windows_version();
        if (!version.display_version.empty()) {
          output["windows_display_version"] = version.display_version;
        }
        if (!version.release_id.empty()) {
          output["windows_release_id"] = version.release_id;
        }
        if (!version.product_name.empty()) {
          output["windows_product_name"] = version.product_name;
        }
        if (!version.current_build.empty()) {
          output["windows_current_build"] = version.current_build;
        }
        if (version.build_number.has_value()) {
          output["windows_build_number"] = version.build_number.value();
        }
        if (version.major_version.has_value()) {
          output["windows_major_version"] = version.major_version.value();
        }
        if (version.minor_version.has_value()) {
          output["windows_minor_version"] = version.minor_version.value();
        }
      } catch (...) {
        // Non-fatal; keep metadata response minimal if enumeration fails.
      }
#endif
      return output;
    }

    nlohmann::json get_session_status(const std::string &) {
      // Status polling runs on the HTTPS event loop. The lifecycle versions of
      // these queries can join capture threads or terminate an exited app,
      // blocking every Web UI request while stream teardown waits after resume.
      // The RTSP and control loops own cleanup; report their current snapshots.
      const int active = rtsp_stream::session_count_no_cleanup();
      const bool app_running = proc::proc.current_app_id() > 0;
      return {
        {"activeSessions", active},
        {"appRunning", app_running},
        {"appName", app_running ? proc::proc.get_last_run_app_name() : ""},
        {"paused", app_running && active == 0},
        {"lastEncoderProbeFailed", video::last_encoder_probe_failed()},
        {"status", true},
      };
    }

    nlohmann::json get_host_stats(const std::string &) {
      const auto stats = host_stats::latest_for_consumer();
      const auto vram_used_bytes = stats.vram_total_bytes > 0 && stats.vram_used_bytes > stats.vram_total_bytes ?
                                     stats.vram_total_bytes :
                                     stats.vram_used_bytes;
      const auto percent = [](auto used, auto total) {
        return total > 0 ? static_cast<double>(used) * 100.0 / static_cast<double>(total) : 0.0;
      };
      return {
        {"cpu_percent", stats.cpu_percent},
        {"cpu_temp_c", stats.cpu_temp_c},
        {"ram_used_bytes", stats.ram_used_bytes},
        {"ram_total_bytes", stats.ram_total_bytes},
        {"ram_percent", percent(stats.ram_used_bytes, stats.ram_total_bytes)},
        {"gpu_percent", stats.gpu_percent},
        {"gpu_encoder_percent", stats.gpu_encoder_percent},
        {"gpu_temp_c", stats.gpu_temp_c},
        {"vram_used_bytes", vram_used_bytes},
        {"vram_total_bytes", stats.vram_total_bytes},
        {"vram_percent", percent(vram_used_bytes, stats.vram_total_bytes)},
        {"net_rx_bps", stats.net_rx_bps},
        {"net_tx_bps", stats.net_tx_bps},
      };
    }

    nlohmann::json get_host_info(const std::string &) {
      const auto &info = host_stats::info();
      return {
        {"cpu_model", info.cpu_model},
        {"gpu_model", info.gpu_model},
        {"cpu_logical_cores", info.cpu_logical_cores},
        {"ram_total_bytes", info.ram_total_bytes},
        {"vram_total_bytes", info.vram_total_bytes},
        {"net_interface", info.net_interface},
        {"net_link_speed_mbps", info.net_link_speed_mbps},
      };
    }

    nlohmann::json list_rtsp_sessions(const std::string &) {
      nlohmann::json sessions = nlohmann::json::array();
      for (const auto &info : stream::get_all_session_info()) {
        sessions.push_back({
          {"uuid", info.uuid},
          {"device_name", info.device_name},
          {"width", info.width},
          {"height", info.height},
          {"fps", info.fps},
          {"encoder_bitrate_kbps", info.encoder_bitrate_kbps},
          {"requested_bitrate_kbps", info.requested_bitrate_kbps},
          {"video_format", info.video_format},
          {"codec", stream::canonical_codec_name(stream::video_format_name(info.video_format))},
          {"hdr", info.hdr},
          {"yuv444", info.yuv444},
          {"audio_channels", info.audio_channels},
          {"stream_gpu_model", info.stream_gpu_model},
          {"state", info.state},
          {"frames_sent", info.frames_sent},
          {"packets_sent", info.packets_sent},
          {"bytes_sent", info.bytes_sent},
          {"idr_requests", info.idr_requests},
          {"invalidate_ref_count", info.invalidate_ref_count},
          {"client_reported_losses", info.client_reported_losses},
          {"encode_latency_ms", round_to(info.encode_latency_ms, 10.0)},
          {"last_frame_index", info.last_frame_index},
          {"uptime_seconds", round_to(info.uptime_seconds, 10.0)},
        });
      }
      return {{"sessions", std::move(sessions)}};
    }

    nlohmann::json get_history(const std::string &) {
      const auto status = session_history::get_history_status();
      return {
        {"path", session_history::read_db_path()},
        {"status", {
          {"available", status.available},
          {"degraded", status.degraded},
          {"dropped_samples", status.dropped_samples},
          {"failed_writes", status.failed_writes},
          {"pending_control_commands", status.pending_control_commands},
          {"pending_priority_commands", status.pending_priority_commands},
          {"pending_regular_commands", status.pending_regular_commands},
          {"pending_samples", status.pending_samples},
        }},
      };
    }

    nlohmann::json list_active_sessions(const std::string &) {
      nlohmann::json sessions = nlohmann::json::array();
      for (const auto &session : session_history::get_active_sessions()) {
        sessions.push_back({
          {"uuid", session.uuid},
          {"protocol", session.protocol},
          {"client_name", session.client_name},
          {"device_name", session.device_name},
          {"app_name", session.app_name},
          {"width", session.width},
          {"height", session.height},
          {"target_fps", session.target_fps},
          {"encoder_bitrate_kbps", session.encoder_bitrate_kbps},
          {"requested_bitrate_kbps", session.requested_bitrate_kbps},
          {"codec", session.codec},
          {"hdr", session.hdr},
          {"yuv444", session.yuv444},
          {"stream_gpu_model", session.stream_gpu_model},
          {"uptime_seconds", round_to(session.uptime_seconds, 10.0)},
          {"actual_fps", round_to(session.actual_fps, 10.0)},
          {"actual_bitrate_kbps", round_to(session.actual_bitrate_kbps, 10.0)},
          {"encode_latency_ms", round_to(session.encode_latency_ms, 10.0)},
          {"frame_interval_jitter_ms", round_to(session.frame_interval_jitter_ms, 100.0)},
          {"frames_sent", session.frames_sent},
          {"bytes_sent", session.bytes_sent},
          {"client_reported_losses", session.client_reported_losses},
          {"idr_requests", session.idr_requests},
        });
      }
      return {{"sessions", std::move(sessions)}};
    }

    nlohmann::json list_logs(const std::string &input) {
      nlohmann::json output {{"current", logging::current_log_file().string()}};
      if (nlohmann::json::parse(input).value("export", false)) {
        logging::log_flush();
        const auto directory = logging::session_log_directory();
        output["directory"] = directory ? nlohmann::json(directory->string()) : nlohmann::json(nullptr);
        output["recent"] = nlohmann::json::array();
        for (const auto &path : logging::recent_session_logs(30)) {
          output["recent"].push_back(path.string());
        }
      }
      return output;
    }

    nlohmann::json update_client(const std::string &input) {
      const auto tree = nlohmann::json::parse(input);
      const auto uuid = tree.at("uuid").get<std::string>();
      if (!tree.contains("device")) {
        return nvhttp::set_client_hdr_profile(uuid, tree.at("hdr_profile").get<std::string>());
      }
      const auto &device = tree["device"];
      std::optional<std::unordered_map<std::string, std::string>> config_overrides;
      if (device.contains("config_overrides")) {
        config_overrides = device["config_overrides"].get<std::unordered_map<std::string, std::string>>();
      }
      std::optional<std::string> hdr_profile;
      if (device.contains("hdr_profile")) {
        hdr_profile = device["hdr_profile"].get<std::string>();
      }
      std::optional<bool> requested_resolution_only;
      if (device.contains("requested_resolution_only")) {
        requested_resolution_only = device["requested_resolution_only"].get<bool>();
      }
      return nvhttp::update_device_info(
        uuid,
        device["name"].get<std::string>(),
        device["display_mode"].get<std::string>(),
        device["output_name_override"].get<std::string>(),
        device["always_use_virtual_display"].get<bool>(),
        device["virtual_display_mode"].get<std::string>(),
        device["virtual_display_layout"].get<std::string>(),
        std::move(config_overrides),
        device["prefer_10bit_sdr"].get<bool>(),
        hdr_profile,
        requested_resolution_only
      );
    }

    nlohmann::json close_app(const std::string &) {
      proc::proc.terminate();
      return {{"status", true}};
    }

    nlohmann::json list_display_devices(const std::string &input) {
      try {
        const auto query = nlohmann::json::parse(input);
        auto detail = display_device::DeviceEnumerationDetail::Minimal;
        if (query.contains("detail")) {
          if (boost::algorithm::to_lower_copy(query["detail"].get<std::string>()) == "full") {
            detail = display_device::DeviceEnumerationDetail::Full;
          }
        } else if (query.contains("full")) {
          const auto value = boost::algorithm::to_lower_copy(query["full"].get<std::string>());
          if (value == "1" || value == "true" || value == "yes") {
            detail = display_device::DeviceEnumerationDetail::Full;
          }
        }
        return nlohmann::json::parse(display_helper_integration::enumerate_devices_json(detail));
      } catch (const std::exception &e) {
        return {{"status", false}, {"error", "Failed to enumerate display devices: "s + e.what()}};
      }
    }

    nlohmann::json reset_display_persistence(const std::string &) {
#ifdef _WIN32
      if (!display_helper_integration::maintenance_available()) {
        return {{"status", false}, {"error", "Display maintenance requires display automation or an active virtual display."}};
      }
#endif
      return {{"status", display_helper_integration::reset_persistence()}};
    }

    void refresh_remote_display_physical_baseline() {
      try {
#ifdef _WIN32
        // An inventory read must not replace a live stream's captured baseline.
        if (remote_display_topology::instance().managed_client_identity_count() != 0) {
          return;
        }
#endif
        const auto devices = nlohmann::json::parse(display_helper_integration::enumerate_devices_json(display_device::DeviceEnumerationDetail::Full));
        if (!devices.is_array()) return;
        std::vector<remote_display_topology::node_t> nodes;
        for (const auto &device : devices) {
          const auto id = device.value("device_id", "");
          const auto label = device.value("friendly_name", device.value("display_name", id));
          if (id.empty()) continue;
#ifdef __linux__
          if (platf::linux_private_display::is_private_output(id)) continue;
#else
          if (boost::algorithm::icontains(label, "virtual display")) continue;
#endif
          remote_display_topology::node_t node;
          node.id = id;
          node.label = label;
          node.physical = true;
          const auto info = device.value("info", nlohmann::json::object());
#ifdef _WIN32
          if (!info.is_object() || !info.value("active", true)) {
            continue;
          }
#endif
          node.active = info.value("active", true);
          node.primary = info.value("primary", false);
#ifdef _WIN32
          // The coordinator may later apply this baseline. A missing origin
          // must never silently become (0,0) for a second physical monitor.
          if (!info.contains("origin_point") || !info["origin_point"].is_object() || !info["origin_point"].contains("x") || !info["origin_point"].contains("y") || !info["origin_point"]["x"].is_number_integer() || !info["origin_point"]["y"].is_number_integer()) {
            continue;
          }
          node.device_id = id;
          node.preexisting = true;
          node.x = info["origin_point"]["x"].get<int>();
          node.y = info["origin_point"]["y"].get<int>();
          if (info.contains("resolution") && info["resolution"].is_object()) {
            node.configured_mode.width = info["resolution"].value("width", node.configured_mode.width);
            node.configured_mode.height = info["resolution"].value("height", node.configured_mode.height);
          }
#endif
          nodes.push_back(std::move(node));
        }
        // Recheck ownership under the coordinator lock: a stream may have started
        // while the Devices page was enumerating displays.
        remote_display_topology::instance().refresh_idle_physical_baseline(std::move(nodes));
      } catch (const std::exception &e) {
        BOOST_LOG(warning) << "Remote display layout could not refresh physical monitor baseline: " << e.what();
      }
    }

    nlohmann::json snapshot_display_layout() {
      std::vector<nlohmann::json> client_nodes;
      for (const auto &client : nvhttp::get_all_clients()) client_nodes.push_back(client);
      auto output = remote_display_topology::instance().snapshot(client_nodes);
      output["layout"] = nvhttp::get_remote_display_layout();
      return output;
    }

    nlohmann::json get_display_layout(const std::string &) {
      refresh_remote_display_physical_baseline();
      return snapshot_display_layout();
    }

    nlohmann::json set_display_layout(const std::string &input) {
      refresh_remote_display_physical_baseline();
      std::string error;
      if (!nvhttp::set_remote_display_layout(nlohmann::json::parse(input), error)) {
        throw std::runtime_error(error);
      }
      auto output = snapshot_display_layout();
      output["applies_on_next_activation"] = true;
      return output;
    }

#if defined(_WIN32) || defined(__linux__)
    nlohmann::json update_rtx_hdr_live(const std::string &input) {
      const auto tree = nlohmann::json::parse(input);
      return proc::proc.update_active_app_live_rtx_hdr_overrides(tree.at("uuid").get<std::string>(), tree.at("overrides").get<std::unordered_map<std::string, std::string>>());
    }

    nlohmann::json terminate_virtual_display(const std::string &) {
      nlohmann::json out;
  #ifdef _WIN32
      const auto result = platf::virtual_display_cleanup::terminate_all("maintenance_api");
      out["status"] = result.virtual_displays_removed;
      out["driver_watchdog_stopped"] = true;
      out["recovery_disengaged"] = true;
      out["virtual_displays_removed"] = result.virtual_displays_removed;
      out["restore_dispatched"] = result.helper_revert_dispatched;
      out["database_restore_applied"] = result.database_restore_applied;
      out["physical_display_recovered"] = result.physical_display_recovered;
      out["watchdogs_stopped"] = true;
  #else
      const auto result = platf::linux_private_display::terminate_all();
      out["status"] = result.virtual_displays_removed;
      out["virtual_displays_removed"] = result.virtual_displays_removed;
      out["topology_restored"] = result.topology_restored;
      out["physical_display_recovered"] = result.physical_display_recovered;
  #endif
      if (!result.virtual_displays_removed) {
        out["error"] = "One or more managed virtual displays could not be removed.";
      }
      return out;
    }
#endif

#ifdef _WIN32
    nlohmann::json get_folders(const std::string &) {
      nlohmann::json out;
      try {
        platf::dxgi::safe_token user_token;
        user_token.reset(platf::dxgi::retrieve_users_token(false));
        for (const auto &[id, key] : {std::pair {&FOLDERID_RoamingAppData, "user_roaming"}, std::pair {&FOLDERID_LocalAppData, "user_local"}}) {
          PWSTR path = nullptr;
          if (SUCCEEDED(SHGetKnownFolderPath(*id, 0, user_token.get(), &path)) && path) {
            out[key] = platf::to_utf8(path);
          }
          CoTaskMemFree(path);
        }
      } catch (...) {
      }
      for (const auto &[csidl, key] : {std::pair {CSIDL_APPDATA, "appdata"}, std::pair {CSIDL_LOCAL_APPDATA, "local_appdata"}, std::pair {CSIDL_COMMON_APPDATA, "common_appdata"}}) {
        wchar_t path[MAX_PATH] = {};
        if (SUCCEEDED(SHGetFolderPathW(nullptr, csidl, nullptr, SHGFP_TYPE_CURRENT, path))) {
          out[key] = platf::to_utf8(path);
        }
      }
      wchar_t path[MAX_PATH] = {};
      if (const auto length = GetTempPathW(MAX_PATH, path); length > 0 && length < MAX_PATH) {
        out["temp"] = platf::to_utf8(path);
      }
      if (const auto length = GetSystemDirectoryW(path, MAX_PATH); length > 0 && length < MAX_PATH) {
        out["system"] = platf::to_utf8(path);
      }
      if (const auto length = GetSystemWindowsDirectoryW(path, MAX_PATH); length > 0 && length < MAX_PATH) {
        out["windows"] = platf::to_utf8(path);
      }
      out["drives"] = nlohmann::json::array();
      const DWORD mask = GetLogicalDrives();
      for (char letter = 'A'; letter <= 'Z'; ++letter) {
        if (mask & (1u << (letter - 'A'))) {
          out["drives"].push_back(std::string {letter, ':', '\\'});
        }
      }
      return out;
    }

    nlohmann::json get_golden_display(const std::string &) {
      display_helper::v2::WinScheduledTaskManager tasks;
      return {
        {"maintenance_available", display_helper_integration::maintenance_available()},
        {"restore_task_state", display_helper::restore_task_state_name(tasks.restore_task_state())},
        {"streaming", rtsp_stream::session_count() > 0},
      };
    }

    nlohmann::json export_golden(const std::string &) {
      if (!display_helper_integration::maintenance_available()) {
        return {{"status", false}, {"error", "Display maintenance requires display automation or an active virtual display."}};
      }
      try {
        return {{"status", display_helper_integration::export_golden_restore()}};
      } catch (...) {
        return {{"status", false}};
      }
    }

    nlohmann::json get_edid_refresh(const std::string &input) {
      const auto query = nlohmann::json::parse(input);
      std::string device_hint;
      for (const auto key : {"device_id", "device", "id", "display"}) {
        device_hint = boost::algorithm::trim_copy(query.value(key, ""));
        if (!device_hint.empty()) {
          break;
        }
      }
      if (device_hint.empty()) {
        throw std::runtime_error("device_id query parameter is required");
      }

      std::vector<int> targets {120, 180, 240, 288};
      if (query.contains("targets")) {
        std::vector<int> parsed;
        std::vector<std::string> parts;
        boost::split(parts, query["targets"].get<std::string>(), boost::is_any_of(","));
        for (auto part : parts) {
          boost::algorithm::trim(part);
          try {
            if (const int hz = std::stoi(part); hz > 0) {
              parsed.push_back(hz);
            }
          } catch (...) {
          }
        }
        if (!parsed.empty()) {
          targets = std::move(parsed);
        }
      }

      const auto result = display_helper_integration::framegen_edid_refresh_support(device_hint, targets);
      if (!result) {
        return {{"status", false}, {"error", "Display device not found for EDID refresh validation."}};
      }
      nlohmann::json out {
        {"status", true},
        {"device_id", result->device_id},
        {"device_label", result->device_label},
        {"edid_present", result->edid_present},
        {"targets", nlohmann::json::array()},
      };
      if (result->max_vertical_hz) {
        out["max_vertical_hz"] = *result->max_vertical_hz;
      }
      if (result->max_timing_hz) {
        out["max_timing_hz"] = *result->max_timing_hz;
      }
      for (const auto &entry : result->targets) {
        out["targets"].push_back({
          {"hz", entry.hz},
          {"supported", entry.supported ? nlohmann::json(*entry.supported) : nlohmann::json(nullptr)},
          {"method", entry.method},
        });
      }
      return out;
    }

    nlohmann::json get_vigem_health(const std::string &) {
      std::string version;
      nlohmann::json out {
        {"installed", platf::is_vigem_installed(&version)},
        // ViGEmBus is only a requirement when nothing else can provide a virtual controller.
        {"required", !platf::is_virtual_gamepad_driver_available()},
      };
      if (!version.empty()) {
        out["version"] = version;
      }
      return out;
    }

    nlohmann::json get_vulkan_hdr_layer(const std::string &) {
      return {{"installed", platf::is_vulkan_hdr_layer_registered()}, {"enabled", config::video.dd.vulkan_hdr_layer}};
    }

    nlohmann::json register_vulkan_hdr_layer(const std::string &) {
      const bool ok = platf::set_vulkan_hdr_layer_enabled(true);
      return {{"status", ok}, {"installed", platf::is_vulkan_hdr_layer_registered()}, {"enabled", config::video.dd.vulkan_hdr_layer}};
    }

    nlohmann::json get_vigembus(const std::string &) {
      std::string version;
      bool installed = false;
      bool compatible = false;
      const auto driver = std::filesystem::path(std::getenv("SystemRoot") ? std::getenv("SystemRoot") : "C:\\Windows") / "System32" / "drivers" / "ViGEmBus.sys";
      if (std::filesystem::exists(driver)) {
        installed = platf::getFileVersionInfo(driver, version);
        if (installed) {
          std::vector<std::string> parts;
          boost::split(parts, version, boost::is_any_of("."));
          if (parts.size() >= 2) {
            const int major = std::stoi(parts[0]);
            const int minor = std::stoi(parts[1]);
            compatible = major > 1 || (major == 1 && minor >= 17);
          }
        }
      }
      return {
        {"installed", installed},
        {"version", version},
        {"version_compatible", compatible},
        {"packaged_version", VIGEMBUS_PACKAGED_VERSION},
        // Drives whether the UI presents a missing ViGEmBus as a problem or as an
        // unused option: Vibeshine's own driver provides controllers without it.
        {"required", !platf::is_virtual_gamepad_driver_available()},
      };
    }

    nlohmann::json install_vigembus(const std::string &) {
      const std::filesystem::path installer = platf::appdata().parent_path() / "scripts" / "vigembus_installer.exe";
      if (!std::filesystem::exists(installer)) {
        return {{"status", false}, {"error", "ViGEmBus installer not found"}};
      }
      std::error_code ec;
      boost::filesystem::path working_dir = boost::filesystem::path(installer.string()).parent_path();
      platf::bp::environment env = platf::bp::this_process::env();
      auto child = platf::run_command(true, false, std::format("{} /quiet", installer.string()), working_dir, env, nullptr, ec, nullptr);
      if (ec) {
        return {{"status", false}, {"error", "Failed to start installer: " + ec.message()}};
      }
      child.wait(ec);
      if (ec) {
        return {{"status", false}, {"error", "Installer failed: " + ec.message()}};
      }
      const int exit_code = child.exit_code();
      nlohmann::json out {{"status", exit_code == 0}, {"exit_code", exit_code}};
      if (exit_code != 0) {
        out["error"] = std::format("Installer exited with code {}", exit_code);
      }
      return out;
    }

    nlohmann::json describe_service_startup(const service_ctrl::startup_state &state) {
      const char *mode = state.start_type == SERVICE_AUTO_START   ? "automatic" :
                         state.start_type == SERVICE_DEMAND_START ? "manual" :
                         state.start_type == SERVICE_DISABLED     ? "disabled" :
                                                                    "unknown";
      return {{"status", state.status}, {"installed", state.installed}, {"automatic", state.automatic}, {"start_type", mode}, {"can_change", state.can_change}, {"error", state.error}, {"error_code", state.error_code}};
    }

    nlohmann::json get_service_startup(const std::string &) {
      return describe_service_startup(service_ctrl::get_service_startup());
    }

    nlohmann::json set_service_startup(const std::string &input) {
      const auto body = nlohmann::json::parse(input);
      if (!body.is_object() || !body.contains("automatic") || !body["automatic"].is_boolean()) {
        throw std::runtime_error("automatic must be a boolean");
      }
      return describe_service_startup(service_ctrl::set_service_startup(body["automatic"].get<bool>()));
    }
#endif
  }  // namespace

  namespace {
    std::size_t append_to_string(char *data, std::size_t size, std::size_t count, void *out) {
      static_cast<std::string *>(out)->append(data, size * count);
      return size * count;
    }

    std::size_t collect_relayed_header(char *data, std::size_t size, std::size_t count, void *out) {
      std::string_view line(data, size * count);
      // curl reports the headers of every response it reads, including 100 Continue
      if (line.starts_with("HTTP/")) {
        static_cast<http_server::headers_t *>(out)->clear();
        return size * count;
      }
      const auto colon = line.find(':');
      if (colon == std::string_view::npos) {
        return size * count;
      }
      std::string name(line.substr(0, colon));
      std::string value(line.substr(colon + 1));
      boost::algorithm::trim(value);
      static const std::set<std::string, std::less<>> dropped {"connection", "content-length", "set-cookie", "transfer-encoding", "keep-alive"};
      if (!dropped.contains(boost::algorithm::to_lower_copy(name))) {
        static_cast<http_server::headers_t *>(out)->emplace(std::move(name), std::move(value));
      }
      return size * count;
    }

  }  // namespace

  relayed_response_t relay_admin_request(const std::string &method, const std::string &path_and_query, const http_server::headers_t &headers, const std::string &body, const std::string &client_uuid, const std::string &client_name) {
    relayed_response_t out;
    CURL *curl = curl_easy_init();
    if (!curl) {
      return out;
    }
    http::configure_curl_tls(curl);
    // Loopback to this server, whose certificate is self-signed
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 0L);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYHOST, 0L);
    const auto url = std::format("https://127.0.0.1:{}{}", net::map_port(PORT_HTTPS), path_and_query);
    curl_easy_setopt(curl, CURLOPT_URL, url.c_str());
    curl_easy_setopt(curl, CURLOPT_CUSTOMREQUEST, method.c_str());
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT_MS, 3000L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT_MS, 120000L);
    if (!body.empty() || method == "POST" || method == "PUT" || method == "PATCH") {
      curl_easy_setopt(curl, CURLOPT_POSTFIELDS, body.data());
      curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE_LARGE, static_cast<curl_off_t>(body.size()));
    }

    curl_slist *request_headers = nullptr;
    static const std::set<std::string, std::less<>> forwarded {"accept", "accept-language", "content-type", "if-none-match", "if-modified-since", "range", "x-csrf-token"};
    for (const auto &[name, value] : headers) {
      if (forwarded.contains(boost::algorithm::to_lower_copy(name))) {
        request_headers = curl_slist_append(request_headers, (name + ": " + value).c_str());
      }
    }
    // Keeps curl from waiting for 100 Continue on large uploads
    request_headers = curl_slist_append(request_headers, "Expect:");
    if (std::string token; rust_webui_get_relay_token(client_uuid.c_str(), client_name.c_str(), &token, rust_write_string)) {
      request_headers = curl_slist_append(request_headers, ("Authorization: Session " + token).c_str());
    }
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, request_headers);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, append_to_string);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &out.body);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, collect_relayed_header);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &out.headers);

    if (const auto result = curl_easy_perform(curl); result == CURLE_OK) {
      long status = 0;
      curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
      out.status = static_cast<int>(status);
    } else {
      BOOST_LOG(warning) << "Web UI relay: " << method << ' ' << path_and_query << " failed: " << curl_easy_strerror(result);
      out.headers.clear();
      out.body.clear();
    }
    curl_slist_free_all(request_headers);
    curl_easy_cleanup(curl);
    return out;
  }

  void init() {
    static constexpr rust_apps_platform_t platform {
      .validate_image = [](rust_str_t path, void *context, rust_write_bytes_t write) {
        const auto validated = proc::validate_app_image_path({path.data, path.length});
        if (validated == DEFAULT_APP_IMAGE_PATH) {
          return false;
        }
        pass_string(context, write, validated);
        return true;
      },
      .hash_image = [](rust_str_t path, void *context, rust_write_bytes_t write) {
        const auto hash = proc::calculate_sha256({path.data, path.length});
        if (hash) {
          pass_string(context, write, *hash);
        }
        return hash.has_value();
      },
      .version_image = [](rust_str_t path, rust_str_t art_version, void *context, rust_write_bytes_t write) {
        pass_string(context, write, proc::configured_app_image_version({path.data, path.length}, {art_version.data, art_version.length}));
      },
      .read_image = [](rust_str_t path, void *context, rust_write_bytes_t write) {
        const auto image = proc::read_configured_app_image({path.data, path.length});
        if (image) {
          pass_string(context, write, *image);
        }
        return image.has_value();
      },
      .lock_file = [](bool lock) {
        if (lock) {
          apps_file_mutex().lock();
        } else {
          apps_file_mutex().unlock();
        }
      },
      .refresh = [] {
        proc::refresh(config::stream.file_apps);
      },
      .apply_live_overrides = []([[maybe_unused]] rust_str_t uuid) {
#if defined(_WIN32) || defined(__linux__)
        (void) proc::proc.update_active_app_live_rtx_hdr_overrides({uuid.data, uuid.length});
#endif
      },
    };
    rust_apps_init(&platform);

    static const auto appdata = platf::appdata().string();
    static const rust_webui_platform_t webui_platform {
      .files = web_ui::files.data(),
      .file_count = web_ui::files.size(),
      .lock_state = [](bool lock) {
        if (lock) {
          statefile::state_mutex().lock();
        } else {
          statefile::state_mutex().unlock();
        }
      },
      .remote_allowed = [](rust_str_t address) {
        return net::from_address({address.data, address.length}) <= http::origin_web_ui_allowed;
      },
      .pin = [](rust_str_t pin, rust_str_t name) {
        return nvhttp::pin({pin.data, pin.length}, {name.data, name.length});
      },
      .restart = [] {
        platf::restart();
      },
      .list_clients = [](void *context, rust_write_bytes_t write) {
        pass_string(context, write, nvhttp::get_all_clients().dump(-1, ' ', false, nlohmann::json::error_handler_t::replace));
      },
      .unpair_client = [](rust_str_t uuid) {
        return nvhttp::unpair_client({uuid.data, uuid.length});
      },
      .unpair_all_clients = [] {
        const bool persisted = nvhttp::erase_all_clients();
        proc::proc.terminate();
        return persisted;
      },
      .disconnect_client = [](rust_str_t uuid) {
        return nvhttp::disconnect_client({uuid.data, uuid.length});
      },
      .config_file = {config::sunshine.config_file.data(), config::sunshine.config_file.size()},
      .appdata = {appdata.data(), appdata.size()},
      .build = {
        {PROJECT_VERSION, sizeof(PROJECT_VERSION) - 1},
        {PROJECT_VERSION_COMMIT, sizeof(PROJECT_VERSION_COMMIT) - 1},
#ifdef PROJECT_VERSION_PRERELEASE
        {PROJECT_VERSION_PRERELEASE, sizeof(PROJECT_VERSION_PRERELEASE) - 1},
#else
        {"", 0},
#endif
#ifdef PROJECT_VERSION_BRANCH
        {PROJECT_VERSION_BRANCH, sizeof(PROJECT_VERSION_BRANCH) - 1},
#else
        {"unknown", 7},
#endif
        {PROJECT_RELEASE_DATE, sizeof(PROJECT_RELEASE_DATE) - 1},
      },
      .apply_config = [](bool hot) {
        if (hot || rtsp_stream::session_count() == 0) {
          config::apply_config_now();
          return true;
        }
        config::mark_deferred_reload();
        return false;
      },
#ifdef _WIN32
      .set_vulkan_hdr_layer = [](bool enabled) {
        platf::set_vulkan_hdr_layer_enabled(enabled);
      },
#else
      .set_vulkan_hdr_layer = nullptr,
#endif
      .set_client_flag = [](rust_str_t uuid_text, rust_str_t field_text, bool value) {
        const std::string uuid {uuid_text.data, uuid_text.length};
        const std::string_view field {field_text.data, field_text.length};
        return field == "enabled"         ? nvhttp::set_client_enabled(uuid, value) :
               field == "allow_sleep"     ? nvhttp::set_client_sleep_allowed(uuid, value) :
               field == "allow_clipboard" ? nvhttp::set_client_clipboard_allowed(uuid, value) :
               field == "allow_windows"   ? nvhttp::set_client_windows_allowed(uuid, value) :
                                            nvhttp::set_client_admin_allowed(uuid, value);
      },
      .update_client = run<update_client>,
      .list_logs = run<list_logs>,
      .get_history = run<get_history>,
      .delete_history_session = [](rust_str_t uuid) {
        return static_cast<int>(session_history::delete_session({uuid.data, uuid.length}));
      },
      .get_metadata = run<get_metadata>,
      .get_session_status = run<get_session_status>,
      .get_host_stats = run<get_host_stats>,
      .get_host_info = run<get_host_info>,
      .list_rtsp_sessions = run<list_rtsp_sessions>,
      .list_active_sessions = run<list_active_sessions>,
      .close_app = run<close_app>,
      .list_display_devices = run<list_display_devices>,
      .reset_display_persistence = run<reset_display_persistence>,
      .get_display_layout = run<get_display_layout>,
      .set_display_layout = run<set_display_layout>,
      .steam = {run<get_steam_status>, run<get_steam_games>, run<sync_steam>, run<launch_steam>},
#ifdef __linux__
      .lutris = {run<get_lutris_status>, run<get_lutris_games>, run<sync_lutris>, run<launch_lutris>},
#else
      .lutris = {},
#endif
#if defined(_WIN32) || defined(__linux__)
      .update_rtx_hdr_live = run<update_rtx_hdr_live>,
      .terminate_virtual_display = run<terminate_virtual_display>,
      .get_frame_limiter = run<get_frame_limiter>,
#else
      .update_rtx_hdr_live = nullptr,
      .terminate_virtual_display = nullptr,
      .get_frame_limiter = nullptr,
#endif
#ifdef _WIN32
      .get_folders = run<get_folders>,
      .get_golden_display = run<get_golden_display>,
      .export_golden = run<export_golden>,
      .get_edid_refresh = run<get_edid_refresh>,
      .get_vigem_health = run<get_vigem_health>,
      .get_vulkan_hdr_layer = run<get_vulkan_hdr_layer>,
      .register_vulkan_hdr_layer = run<register_vulkan_hdr_layer>,
      .get_vigembus = run<get_vigembus>,
      .install_vigembus = run<install_vigembus>,
      .get_service_startup = run<get_service_startup>,
      .set_service_startup = run<set_service_startup>,
      .get_rtss = run<get_rtss>,
      .get_lossless_scaling = run<get_lossless_scaling>,
      .convert_to_png = [](rust_str_t source, rust_str_t destination) {
        const std::string source_path {source.data, source.length};
        const std::string destination_path {destination.data, destination.length};
        return platf::img::convert_to_png_96dpi({source_path.begin(), source_path.end()}, {destination_path.begin(), destination_path.end()});
      },
#endif
    };
    rust_webui_init(&webui_platform);
  }

  void start() {
    platf::set_thread_name("confighttp");
    auto shutdown_event = mail::man->event<bool>(mail::shutdown);

    const auto port_https = net::map_port(PORT_HTTPS);
    const auto address_family = net::af_from_enum_string(config::sunshine.address_family);
    const auto cert = file_handler::read_file(config::nvhttp.cert.c_str());
    const auto pkey = file_handler::read_file(config::nvhttp.pkey.c_str());
    const rust_service_t webui {rust_webui_start(net::get_bind_address(address_family).c_str(), port_https, cert.c_str(), pkey.c_str())};
    if (webui) {
      BOOST_LOG(info) << "Configuration UI available at ["sv << get_web_ui_url() << "]";
    } else {
      BOOST_LOG(fatal) << "Couldn't start Configuration HTTPS server on port ["sv << port_https << ']';
      shutdown_event->raise(true);
    }

    // Wait for any event
    shutdown_event->view();
  }
}  // namespace confighttp
