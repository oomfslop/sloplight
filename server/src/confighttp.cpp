/**
 * @file src/confighttp.cpp
 * @brief The live platform and session state behind the web UI, which Rust serves.
 */
#define BOOST_BIND_GLOBAL_PLACEHOLDERS

// standard includes
#include <filesystem>

// lib includes
#include <nlohmann/json.hpp>

// local includes
#include "confighttp.h"
#include "globals.h"
#include "logging.h"
#include "platform/common.h"
#include "rtsp.h"
#include "rust_video.h"
#include "rust_web.h"
#include "stream.h"
#include "utility.h"
#include "video.h"
#include "web_ui.h"

#ifdef _WIN32
  #include "platform/windows/image_convert.h"
  #include "platform/windows/misc.h"
  #include "platform/windows/virtual_display.h"

  #include <windows.h>
#elif defined(__linux__)
  #include "platform/linux/capture_status.h"
#endif

using namespace std::literals;

namespace confighttp {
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
        {"encode_latency_ms", info.encode_latency_ms},
        {"last_frame_index", info.last_frame_index},
        {"uptime_seconds", info.uptime_seconds},
      });
    }
    return {{"sessions", std::move(sessions)}};
  }

  namespace {

    nlohmann::json get_metadata(const std::string &) {
      nlohmann::json output;
      // UI status reads must never start a capture or probe an encoder.
      rust_video_modes_t encoder_caps;
      const bool probe_complete = rust_video_get_advertised_modes(false, &encoder_caps, nullptr, [](void *, const std::uint8_t *, std::size_t) {});
      output["encoder_status"] = {
        {"state", probe_complete ? "ready" : rust_video_has_attempted_probe() ? "failed" : "unknown"},
        {"h264", probe_complete},
        {"hevc", probe_complete && encoder_caps.hevc >= 2},
        {"av1", probe_complete && encoder_caps.av1 >= 2},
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
#elif defined(_WIN32)
      const auto driver_snapshot = VDISPLAY::vDisplayDriverStatusSnapshot();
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
  }  // namespace

  void init() {
    rust_apps_init(SUNSHINE_ASSETS_DIR);

    static const auto appdata = platf::appdata().string();
    static const rust_webui_platform_t webui_platform {
      .files = web_ui::files.data(),
      .file_count = web_ui::files.size(),
      .restart = [] {
        platf::restart();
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
      .count_sessions = rtsp_stream::session_count,
      .has_encoder_probe_failed = rust_video_has_failed_probe,
#ifdef _WIN32
      .set_vulkan_hdr_layer = platf::set_vulkan_hdr_layer_enabled,
#else
      .set_vulkan_hdr_layer = nullptr,
#endif
      .get_metadata = rust_run_query<get_metadata>,
#ifdef _WIN32
      .is_vulkan_hdr_layer_registered = platf::is_vulkan_hdr_layer_registered,
      .is_gamepad_driver_available = platf::is_virtual_gamepad_driver_available,
      .vigembus_version = {VIGEMBUS_PACKAGED_VERSION, sizeof(VIGEMBUS_PACKAGED_VERSION) - 1},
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

    const rust_service_t webui {rust_webui_start()};
    if (!webui) {
      shutdown_event->raise(true);
    }

    // Wait for any event
    shutdown_event->view();
  }
}  // namespace confighttp
