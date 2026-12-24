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

  void init_process() {
    static const rust_process_platform_t platform {
      .shutdown_requested = [] {
        return mail::man && mail::man->event<bool>(mail::shutdown)->peek();
      },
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

    auto *servers = rust_nvhttp_start();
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
