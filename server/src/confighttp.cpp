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
#include "rust_video.h"
#include "rust_web.h"
#include "utility.h"
#include "video.h"
#include "web_ui.h"

#ifdef _WIN32
  #include "platform/windows/misc.h"

  #include <windows.h>
#elif defined(__linux__)
  #include "rust_linux_capture.h"
#endif

using namespace std::literals;

namespace confighttp {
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
      const bool managed_active = rust_linux_capture_is_managed();
      output["capture_status"] = {
        {"configured_backend", config::video.capture},
        {"observed_backend", managed_active ? "kms" : "unknown"},
        {"managed_event_driven", managed_active},
        {"virtual_display_configured", config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled},
      };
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
