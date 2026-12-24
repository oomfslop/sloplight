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
#include "platform/common.h"
#include "rust_games.h"
#ifndef _WIN32
  #include "boost_process_shim.h"
  #include "managed_app_focus.h"
#endif
#ifdef _WIN32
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

#ifndef _WIN32
  namespace {
    std::string_view to_view(rust_str_t text) {
      return {text.data, text.length};
    }

    const rust_nvhttp_platform_t rust_platform {
      .get_mac_address = [](rust_str_t local, void *context, rust_write_bytes_t write) {
        rust_pass_string(context, write, platf::get_mac_address(to_view(local)));
      },
    };
  }  // namespace
#endif

  void init_process() {
#ifndef _WIN32
    static std::unique_ptr<managed_app_focus::session> focus;
    static constexpr auto to_string = [](rust_str_t value) {
      return std::string {value.data, value.length};
    };
    static constexpr auto to_paths = [](const rust_str_t *dirs, std::size_t count) {
      std::vector<std::filesystem::path> paths;
      for (std::size_t i = 0; i < count; ++i) paths.emplace_back(to_string(dirs[i]));
      return paths;
    };
#endif
    static const rust_process_platform_t platform {
#ifndef _WIN32
      .start_focus = [](rust_str_t kind, rust_str_t id, const rust_str_t *dirs, std::size_t count) {
        focus = managed_app_focus::start({to_string(kind), to_string(id), to_paths(dirs, count)}, {config::app_focus.attempts, config::app_focus.timeout_secs, config::app_focus.exit_on_first});
      },
      .stop_focus = [] {
        focus.reset();
      },
#endif
      .shutdown_requested = [] {
        return mail::man && mail::man->event<bool>(mail::shutdown)->peek();
      },
#ifndef _WIN32
      .reap_detached = [] {
        boost_process_shim::child::reap_detached();
      },
#endif
    };
    rust_process_init(&platform);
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

#ifdef _WIN32
    auto *servers = rust_nvhttp_start();
#else
    auto *servers = rust_nvhttp_start(&rust_platform);
#endif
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
