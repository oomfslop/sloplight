/**
 * @file src/nvhttp.cpp
 * @brief Definitions for the nvhttp (GameStream) server.
 */
// macros
#define BOOST_BIND_GLOBAL_PLACEHOLDERS

// standard includes
#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <format>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <ranges>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

// lib includes
#include <boost/algorithm/string/predicate.hpp>

// local includes
#include "rust.h"
#include "globals.h"
#include "rust_stats.h"
#include "logging.h"
#include "nvhttp.h"
#include "power_action.h"
#include "platform/common.h"
#include "managed_app_focus.h"
#include "rust_games.h"
#ifdef _WIN32
  #include "platform/windows/misc.h"
  #include "rust_win_platform.h"
#elif defined(__linux__)
  #include "rust_linux_capture.h"
#endif

#include "rust_desk.h"
#include "rust_stream.h"
#include "rust_video.h"
#include "rust_web.h"
#include "utility.h"
#include "video.h"

using namespace std::literals;

namespace nvhttp {

#ifdef _WIN32
  namespace {
    void log_http_encoder_capabilities(
      const rust_video_modes_t &caps,
      bool probe_complete,
      std::string_view adapter_identity,
      std::string_view reason
    ) {
      if (!rust_log_is_enabled(debug.severity)) {
        return;
      }
      const auto message = std::format(
        "HTTP encoder capabilities: adapter='{}', probe_complete={}, hdr={}, hevc_mode={}, av1_mode={}, pyrowave_mode={}, yuv444=[{},{},{}], yuv444_10bit=[{},{},{}], source={}.",
        adapter_identity,
        probe_complete,
        caps.hevc == 3 || caps.av1 == 3,
        caps.hevc,
        caps.av1,
        caps.pyrowave,
        caps.yuv444[0][0],
        caps.yuv444[1][0],
        caps.yuv444[2][0],
        caps.yuv444[0][1],
        caps.yuv444[1][1],
        caps.yuv444[2][1],
        reason
      );
      // Discovery and web UI polling share this snapshot. Serialize comparison
      // and emission so concurrent identical responses produce one Debug line.
      static std::mutex mutex;
      static std::string last_message;
      std::lock_guard lock {mutex};
      auto &logger = message == last_message ? verbose : debug;
      BOOST_LOG(logger) << message;
      last_message = message;
    }

    rust_video_modes_t advertised_encoder_capabilities_for_http() {
      std::uint64_t idle_virtual_adapter_hint = 0;
      if (config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled &&
          !rust_stream_has_activity()) {
        idle_virtual_adapter_hint = rust_video_set_preferred_adapter_hint();
      }
      auto idle_virtual_adapter_hint_guard = util::fail_guard([&] {
        if (idle_virtual_adapter_hint) {
          rust_video_clear_adapter_hint(idle_virtual_adapter_hint);
        }
      });

      std::string adapter_identity;
      const auto publish = [&adapter_identity](
                             rust_video_modes_t caps,
                             const bool probe_complete,
                             const std::string_view reason
                           ) {
        log_http_encoder_capabilities(caps, probe_complete, adapter_identity, reason);
        return caps;
      };

      bool probe_complete = false;
      rust_video_modes_t caps;
      const auto get_caps = [&](bool probe) {
        adapter_identity.clear();
        probe_complete = rust_video_get_advertised_modes(probe, &caps, &adapter_identity, [](void *context, const std::uint8_t *data, std::size_t length) {
          static_cast<std::string *>(context)->assign(reinterpret_cast<const char *>(data), length);
        });
      };
      get_caps(false);
      if (probe_complete) {
        return publish(std::move(caps), true, "matching-cache");
      }

      // Session starts publish their pending owner while holding this gate.
      // Hold it through the idle decision and temporary-display probe so a
      // new start cannot enter between the counter samples below.
      if (!rust_stream_try_lock_lifecycle()) {
        return publish(std::move(caps), false, "lifecycle-gate");
      }
      auto lifecycle_lock = util::fail_guard(rust_stream_unlock_lifecycle);
      get_caps(false);
      if (probe_complete) {
        return publish(std::move(caps), true, "matching-cache-after-gate");
      }

      if (rust_stream_is_busy()) {
        return publish(std::move(caps), false, "active-or-stopping-session");
      }

      get_caps(true);
      return publish(std::move(caps), probe_complete, "idle-probe");
    }
  }  // namespace
#endif

  namespace {
    constexpr std::size_t clipboard_formats_max_bytes = 32U * 1024U * 1024U;

    std::string_view to_view(rust_str_t text) {
      return {text.data, text.length};
    }

    const rust_launch_platform_t launch_platform {
      .get_capture_outputs = [](void *context, rust_write_bytes_t write) {
#ifdef __linux__
        rust_linux_capture_get_names(context, write);
#else
        for (const auto &name : platf::display_names()) {
          rust_pass_string(context, write, name);
        }
#endif
      },
    };

    const rust_nvhttp_platform_t rust_platform {
      .sleep_supported = power_action::native_sleep_supported,
      .sleep = power_action::native_sleep,
      .get_clipboard = [](bool formats, void *context, rust_write_bytes_t write) {
        rust_pass_string(context, write, formats ? platf::get_clipboard_formats(clipboard_formats_max_bytes) : platf::get_clipboard());
      },
      .get_clipboard_sequence = platf::get_clipboard_sequence,
      .set_clipboard = [](bool formats, rust_str_t content) {
        return formats ? platf::set_clipboard_formats({content.data, content.length}) : platf::set_clipboard({content.data, content.length});
      },
      .get_encoder_caps = [](void *context, rust_write_bytes_t write) {
#ifdef _WIN32
        const auto caps = advertised_encoder_capabilities_for_http();
#else
        rust_video_modes_t caps;
        rust_video_get_advertised_modes(true, &caps, nullptr, [](void *, const std::uint8_t *, std::size_t) {});
#endif
        const nlohmann::json json {
          {"hevc_mode", caps.hevc},
          {"av1_mode", caps.av1},
          {"pyrowave_mode", caps.pyrowave},
          {"yuv444", caps.yuv444},
        };
        rust_pass_string(context, write, json.dump());
      },
      .get_mac_address = [](rust_str_t local, void *context, rust_write_bytes_t write) {
        rust_pass_string(context, write, platf::get_mac_address(to_view(local)));
      },
    };
  }  // namespace

  void init_process() {
    static std::unique_ptr<managed_app_focus::session> focus;
    static constexpr auto to_string = [](rust_str_t value) {
      return std::string {value.data, value.length};
    };
    static constexpr auto to_paths = [](const rust_str_t *dirs, std::size_t count) {
      std::vector<std::filesystem::path> paths;
      for (std::size_t i = 0; i < count; ++i) paths.emplace_back(to_string(dirs[i]));
      return paths;
    };
    static const rust_process_platform_t platform {
      .start_focus = [](rust_str_t kind, rust_str_t id, const rust_str_t *dirs, std::size_t count) {
        focus = managed_app_focus::start({to_string(kind), to_string(id), to_paths(dirs, count)}, {config::app_focus.attempts, config::app_focus.timeout_secs, config::app_focus.exit_on_first});
      },
      .stop_focus = [] {
        focus.reset();
      },
      .shutdown_requested = [] {
        return mail::man && mail::man->event<bool>(mail::shutdown)->peek();
      },
      .reap_detached = [] {
#ifndef _WIN32
        boost_process_shim::child::reap_detached();
#endif
      },
    };
    rust_process_init(&platform);
    rust_launch_init(&launch_platform);
  }

  void start() {
    platf::set_thread_name("nvhttp");
    auto shutdown_event = mail::man->event<bool>(mail::shutdown);

    // Do not expose a newly generated uniqueid when durable pairing state is
    // unavailable, but do not exit either: that put the host in a service
    // restart loop and took the Web UI down with it. Keep the rest of the
    // host up and retry until the filesystem or profile issue is repaired.
    std::chrono::seconds retry_delay = 15s;
    while (!rust_servers_load_state()) {
      BOOST_LOG(error) << "Pairing and streaming are unavailable because durable pairing state could not be loaded; retrying in "sv
                       << retry_delay.count() << " seconds."sv;
      if (shutdown_event->view(retry_delay)) {
        return;
      }
      retry_delay = std::min<std::chrono::seconds>(retry_delay * 2, 5min);
    }

    auto *servers = rust_nvhttp_start(&rust_platform);
    if (!servers) {
      shutdown_event->raise(true);
    }
#ifdef _WIN32
    rust_hotkeys_start_end_stream();
    auto stop_hotkey = util::fail_guard([] { rust_hotkeys_stop_end_stream(); });
#endif

    // Wait for any event
    shutdown_event->view();

#ifdef __linux__
    rust_nvhttp_stop_admission();
    if (const char *machine_host = std::getenv("VIBESHINE_MACHINE_HOST"); machine_host && machine_host[0] == '1' && machine_host[1] == '\0') {
      // Publish the handoff fence before any session destructor can recompose,
      // restore, or disconnect a compositor-owned output.
      rust_linux_display_preserve_for_shutdown();
    }
#endif

#ifdef _WIN32
    rust_hotkeys_stop_end_stream();
    stop_hotkey.disable();
#endif
    if (servers) {
      rust_stop_service(servers);
    }
    rust_nvhttp_join();
    rust_hardware_metrics_stop();
    rust_stream_shut_down();
  }
}  // namespace nvhttp
