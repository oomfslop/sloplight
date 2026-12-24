/**
 * @file src/main.cpp
 * @brief Definitions for the main entry point for Sunshine.
 */
// standard includes
#include <algorithm>
#include <atomic>
#include <cerrno>
#include <codecvt>
#include <condition_variable>
#include <csignal>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <mutex>
#include <system_error>
#include <thread>

// local includes
#include "audio.h"
#include "capture_recovery.h"
#include "confighttp.h"
#include "discovery.h"
#include "entry_handler.h"
#include "globals.h"
#include "host_stats.h"
#include "httpcommon.h"
#include "logging.h"
#include "main.h"
#include "nvhttp.h"
#include "pairing_recovery.h"
#include "pyrowave_host.h"
#include "rtsp.h"
#include "system_tray.h"
#include "version_compare.h"
#include "video.h"
#include "session_history.h"
#include "shutdown_phase.h"
#include "rust.h"
#include "rust_desk.h"
#include "rust_audio.h"
#include "stream.h"

#include <nlohmann/json.hpp>
#ifdef _WIN32
  #include <shellapi.h>
  #include <shobjidl.h>

  #include "src/display_helper_integration.h"
  #include "src/platform/windows/frame_limiter_nvcp.h"
  #include "src/platform/windows/hotkey_manager.h"
  #include "src/platform/windows/misc.h"
  #include "src/platform/windows/rtx_hdr_runtime.h"
  #include "src/platform/windows/startup_encoder_probe_policy.h"
  #include "src/platform/windows/utf_utils.h"
  #include "src/platform/windows/virtual_display.h"
  #include "src/stream.h"

  #include <boost/algorithm/string/predicate.hpp>
#elif defined(__linux__)
  #include "src/platform/linux/capability_sanitizer.h"
  #include "src/platform/linux/maintenance_cli.h"
  #include "src/platform/linux/rtx_hdr_runtime.h"
  #include "src/rust.h"

  #include <pthread.h>
#endif

extern "C" {
#include "rswrapper.h"
}

using namespace std::literals;

#ifndef __linux__
std::map<int, std::function<void()>> signal_handlers;

  #ifdef _WIN32
    #define WIDEN_STRING_LITERAL_IMPL(value) L##value
    #define WIDEN_STRING_LITERAL(value) WIDEN_STRING_LITERAL_IMPL(value)
  #endif

void on_signal_forwarder(int sig) {
  signal_handlers.at(sig)();
}

template<class FN>
void on_signal(int sig, FN &&fn) {
  signal_handlers.emplace(sig, std::forward<FN>(fn));

  std::signal(sig, on_signal_forwarder);
}
#endif

namespace {
  static_assert(std::atomic_bool::is_always_lock_free, "shutdown signal flag must be lock-free in a signal handler");

  class shutdown_deadline_t {
  public:
    explicit shutdown_deadline_t(std::atomic_bool *signal_requested, bool supervised_machine_host, shutdown_phase::tracker_t &shutdown_phase):
        signal_requested_ {signal_requested},
        supervised_machine_host_ {supervised_machine_host},
        shutdown_phase_ {shutdown_phase} {
      // The machine host runs under systemd with SendSIGKILL=no so that the
      // display topology survives a stop. That makes this watchdog the only
      // thing that can end a shutdown whose joins never return: without it a
      // hung host outlives its unit, keeps the ports, and blocks every
      // upgrade and restart until someone kills it by hand. The preserve
      // request was already made when the signal arrived, so a forced exit
      // after the deadline loses nothing that a graceful exit would keep.
      try {
        worker_ = std::jthread([this](std::stop_token) {
          run();
        });
      } catch (const std::system_error &e) {
        BOOST_LOG(error) << "Unable to create the shutdown deadline watchdog: " << e.what();
      }
    }

    shutdown_deadline_t(const shutdown_deadline_t &) = delete;
    shutdown_deadline_t &operator=(const shutdown_deadline_t &) = delete;

    ~shutdown_deadline_t() {
      complete();
    }

    void arm() {
      if (!worker_.joinable()) {
        return;
      }
      std::lock_guard lock {mutex_};
      if (state_ == state_e::idle) {
        state_ = state_e::armed;
        cv_.notify_one();
      }
    }

    void complete() {
      {
        std::lock_guard lock {mutex_};
        if (state_ != state_e::firing) {
          state_ = state_e::completed;
        }
        cv_.notify_one();
      }

      // This object is owned by main(), never by its worker. Joining here
      // prevents a deadline thread from escaping into CRT/static teardown.
      if (worker_.joinable()) {
        worker_.join();
      }
    }

  private:
    enum class state_e {
      idle,
      armed,
      completed,
      firing,
    };

    void run() {
      std::unique_lock lock {mutex_};
      while (state_ == state_e::idle && (!signal_requested_ || !signal_requested_->load(std::memory_order_relaxed))) {
        // The Linux signal-wait thread may publish shutdown before main reaches
        // shutdown_event->view(). Poll the flag so that early startup remains
        // covered without doing lock-taking work in asynchronous signal context.
        cv_.wait_for(lock, std::chrono::milliseconds(50));
      }
      if (state_ == state_e::idle) {
        state_ = state_e::armed;
      }
      if (state_ != state_e::armed) {
        return;
      }

      // The machine host's unit allows 20 seconds for a stop; leave a margin so
      // the forced exit lands before systemd gives up on the unit.
      const auto deadline = supervised_machine_host_ ? std::chrono::seconds(15) : std::chrono::seconds(10);
      if (cv_.wait_until(lock, std::chrono::steady_clock::now() + deadline, [this] {
            return state_ != state_e::armed;
          })) {
        return;
      }

      // Completion and expiry serialize through mutex_. A recovered shutdown
      // therefore cannot leave a stale timer behind to trap later.
      state_ = state_e::firing;
      lock.unlock();
      BOOST_LOG(fatal) << deadline.count() << " seconds passed, yet Sunshine's still running: Forcing shutdown; active shutdown phase: "sv
                       << shutdown_phase_.current_name();
      if (supervised_machine_host_) {
        // A trap would leave the process (and its ports) behind for systemd,
        // which is exactly the orphan this deadline exists to prevent.
        logging::log_flush();
        std::_Exit(lifetime::desired_exit_code);
      }
      lifetime::debug_trap();
    }

    std::mutex mutex_;
    std::condition_variable cv_;
    state_e state_ {state_e::idle};
    std::atomic_bool *signal_requested_ = nullptr;
    bool supervised_machine_host_ = false;
    shutdown_phase::tracker_t &shutdown_phase_;
    std::jthread worker_;
  };
}  // namespace

std::map<std::string_view, std::function<int(const char *name, int argc, char **argv)>> cmd_to_func {
  {"creds"sv, [](const char *name, int argc, char **argv) {
     return args::creds(name, argc, argv);
   }},
  {"help"sv, [](const char *name, int argc, char **argv) {
     return args::help(name);
   }},
  {"version"sv, [](const char *name, int argc, char **argv) {
     return args::version();
   }},
#ifdef _WIN32
  {"restore-nvprefs-undo"sv, [](const char *name, int argc, char **argv) {
     return args::restore_nvprefs_undo();
   }},
#endif
};

#ifdef _WIN32
LRESULT CALLBACK SessionMonitorWindowProc(HWND hwnd, UINT uMsg, WPARAM wParam, LPARAM lParam) {
  switch (uMsg) {
    case WM_CLOSE:
      DestroyWindow(hwnd);
      return 0;
    case WM_DESTROY:
      PostQuitMessage(0);
      return 0;
    case WM_ENDSESSION:
      {
        if (!wParam) {
          return 0;
        }

        // Trigger async shutdown so the message loop keeps pumping.
        // When the main thread's cleanup guard runs, it will
        // PostMessage(WM_CLOSE) to this window, which dispatches
        // through the outer GetMessage loop → WM_CLOSE → DestroyWindow
        // → WM_DESTROY → PostQuitMessage → GetMessage returns 0 →
        // thread exits.
        //
        // Previously this called exit_sunshine(0, false) which blocked
        // the thread in a sleep loop, starving the message pump.  That
        // prevented WM_CLOSE from ever being processed, the join
        // timed out, the thread was detached, and the still-running
        // thread crashed during CRT atexit cleanup (abort/FAST_FAIL).
        BOOST_LOG(info) << "Received WM_ENDSESSION"sv;
        lifetime::exit_sunshine(0, true);
        return 0;
      }
    default:
      return DefWindowProc(hwnd, uMsg, wParam, lParam);
  }
}

WINAPI BOOL ConsoleCtrlHandler(DWORD type) {
  if (type == CTRL_CLOSE_EVENT) {
    BOOST_LOG(info) << "Console closed handler called";
    lifetime::exit_sunshine(0, false);
  }
  return FALSE;
}
#endif

int main(int argc, char *argv[]) {
#ifdef __linux__
  #ifdef SUNSHINE_BUILD_STEAMOS
  if (platf::linux_cli::command(argc, argv)) {
    std::fputs("Vibeshine: native Linux maintenance commands are unavailable in the SteamOS user bundle.\n", stderr);
    return 2;
  }
  #else
  // Maintenance never enters host initialization. In particular, sudo must
  // reach the root-owned administrative helper before the host-only capability
  // policy rejects a root process. No configuration or logging is parsed here.
  if (const auto result = platf::linux_cli::dispatch(argc, argv)) {
    return *result;
  }
  #endif
  if (!platf::linux_security::sanitize_startup_capabilities()) {
    const int error_number = errno ? errno : EPERM;
    std::fprintf(stderr, "Vibeshine: failed to sanitize Linux startup capabilities: %s\n",
                 std::strerror(error_number));
    return 1;
  }
  // Block termination before any worker or GPU resource can exist. Every
  // subsequently created thread inherits this mask; one dedicated sigwait()
  // thread consumes the signal synchronously in ordinary thread context.
  sigset_t termination_signal_set;
  sigemptyset(&termination_signal_set);
  sigaddset(&termination_signal_set, SIGINT);
  sigaddset(&termination_signal_set, SIGTERM);
  if (const int error_number = pthread_sigmask(SIG_BLOCK, &termination_signal_set, nullptr); error_number != 0) {
    std::fprintf(stderr, "Vibeshine: failed to block termination signals: %s\n", std::strerror(error_number));
    return 1;
  }
  const char *machine_host_environment = std::getenv("VIBESHINE_MACHINE_HOST");
  const bool supervised_machine_host =
    machine_host_environment && machine_host_environment[0] == '1' &&
    machine_host_environment[1] == '\0';
#else
  constexpr bool supervised_machine_host = false;
#endif

  lifetime::argv = argv;

  // Staged packages must report their version before assets or a user profile
  // exist. Keep this query independent of configuration and host startup.
  if (argc == 2 && argv[1] == "--version"sv) {
    std::printf("%s version: %s commit: %s\n", PROJECT_NAME, PROJECT_VERSION, PROJECT_VERSION_COMMIT);
    return 0;
  }

#ifdef SUNSHINE_BUILD_STEAMOS
  // Resolve assets from the executable's release, including launches outside
  // the wrapper and upgrades which switch the "current" symlink underneath us.
  std::error_code bundle_error;
  const auto bundle_executable = std::filesystem::read_symlink("/proc/self/exe", bundle_error);
  if (!bundle_error) {
    std::filesystem::current_path(bundle_executable.parent_path().parent_path(), bundle_error);
  }
  if (bundle_error) {
    std::fprintf(stderr, "Vibeshine: cannot resolve SteamOS bundle: %s\n", bundle_error.message().c_str());
    return 1;
  }
#endif

#ifdef _WIN32
  // Avoid searching the PATH in case a user has configured their system insecurely
  // by placing a user-writable directory in the system-wide PATH variable.
  SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32);

  setlocale(LC_ALL, "C");

  // Launched as the signed-in user by the host's clipboard sync
  if (argc == 3 && argv[1] == "--clipboard-read"sv) {
    return platf::run_clipboard_read_command(std::strtoull(argv[2], nullptr, 10));
  }
#endif

  // Explicit snapshot copies only: recover without parsing the host profile,
  // repairing its ACLs, initializing logging or changing driver preferences.
  if (const auto result = pairing_recovery::dispatch_native(argc, argv, std::cout, std::cerr)) {
    return *result;
  }

#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
  // Use UTF-8 conversion for the default C++ locale (used by boost::log)
  std::locale::global(std::locale(std::locale(), new std::codecvt_utf8<wchar_t>));
#pragma GCC diagnostic pop

  mail::man = std::make_shared<safe::mail_raw_t>();

  rust_set_logger([](int severity, const char *message, std::size_t length) {
    static constexpr std::array loggers {&verbose, &debug, &info, &warning, &error};
    BOOST_LOG(*loggers[severity]) << std::string_view {message, length};
  });

  // Exceptions must not unwind through Rust
  static const auto catch_exception = [](auto &&f) -> const char * {
    static thread_local std::string error;
    try {
      f();
      return nullptr;
    } catch (const std::exception &e) {
      error = e.what();
    } catch (...) {
      error = "unknown exception";
    }
    return error.c_str();
  };
  static const rust_config_platform_t config_platform {
    .get_context = [](void *context, rust_write_bytes_t write) {
      return catch_exception([&] {
        nlohmann::json gamepads = nlohmann::json::array();
        for (const auto &gamepad : platf::supported_gamepads(nullptr)) {
          gamepads.push_back(gamepad.name);
        }
        const auto json = nlohmann::json {
          {"appdata", platf::appdata().string()},
          {"assets", SUNSHINE_ASSETS_DIR},
          {"host_name", platf::get_host_name()},
#ifdef SUNSHINE_BUILD_STEAMOS
          {"default_gamepad", "xone"},
#else
          {"default_gamepad", gamepads.front()},
#endif
          {"gamepads", gamepads},
          {"min_log_level", version_compare::is_prerelease_channel(PROJECT_VERSION) ? 1 : 2},
#ifdef _WIN32
          {"windows_11", platf::is_windows_11_or_later()},
#endif
        }.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace);
        write(context, reinterpret_cast<const std::uint8_t *>(json.data()), json.size());
      });
    },
    .apply = [] {
      return catch_exception([] {
        http::refresh_origin_acl();
#ifdef _WIN32
        platf::hotkey::update_end_stream_hotkey(config::video.dd.end_stream_hotkey, config::video.dd.end_stream_hotkey_modifiers);
        platf::hotkey::update_restore_hotkey(config::video.dd.snapshot_restore_hotkey, config::video.dd.snapshot_restore_hotkey_modifiers);
#elif defined(__linux__)
        platf::rtx_hdr::notify_live_settings_changed();
#endif
      });
    },
    .reload = [](bool stats_changed, bool log_level_changed) {
      return catch_exception([&] {
        if (stats_changed) {
          host_stats::configuration_changed();
        }
        session_history::reload_settings();
        if (log_level_changed) {
          logging::reconfigure_min_log_level(config::sunshine.min_log_level);
        }
      });
    },
    .has_stream_sessions = [] {
      // Runs under the configuration write gate: no side effects and no lifecycle gate, which
      // stream startup takes before the configuration read gate
      bool active = true;
      if (const auto failure = catch_exception([&] {
            active = rtsp_stream::has_pending_launch_or_startup() ||
                     rtsp_stream::session_count_no_cleanup() > 0 ||
                     stream::session::running_sessions.load(std::memory_order_acquire) != 0 ||
                     stream::session::teardown_sessions.load(std::memory_order_acquire) != 0;
          })) {
        BOOST_LOG(error) << "Couldn't check for stream sessions: " << failure;
      }
      return active;
    },
#ifdef _WIN32
    .notify_rtx_hdr = [] {
      return catch_exception(platf::rtx_hdr::notify_live_settings_changed);
    },
    .should_defer_output = [](const char *output) {
      bool defer = false;
      if (const auto failure = catch_exception([&] {
            const std::string name = output;
            defer = !name.empty() &&
                    (VDISPLAY::is_virtual_display_selection(name) || VDISPLAY::is_virtual_display_output(name)) &&
                    platf::is_lock_screen_active() &&
                    VDISPLAY::has_active_physical_display();
          })) {
        BOOST_LOG(error) << "Couldn't check the lock screen for a virtual output: " << failure;
      }
      return defer;
    },
#endif
  };
  std::string config_error;
  const int launch = rust_config_init(sizeof(config::settings_t), &config_platform, argc, argv, &config_error, rust_write_string);
  if (launch < 0) {
    BOOST_LOG(fatal) << "Mismatched settings: "sv << config_error;
    return 1;
  }
  if (launch == 1) {
    logging::print_help(*argv);
    return 0;
  }
  if (!config_error.empty()) {
    BOOST_LOG(fatal) << "Failed to apply config: "sv << config_error;
#ifdef _WIN32
    // UCRT64 raises an access denied exception if launching from the shortcut
    // as non-admin and the config folder is not yet present; we can defer
    // so that service instance will do the work instead.
    if (!(launch & 2)) {
      BOOST_LOG(fatal) << "To relaunch Sunshine successfully, use the shortcut in the Start Menu. Do not run Sunshine.exe manually."sv;
      std::this_thread::sleep_for(10s);
      return 0;
    }
#else
    return 0;
#endif
  }
#ifdef _WIN32
  // We have to wait until the config is loaded to handle these launches,
  // because we need to have the correct base port loaded in our config.
  // Exception: UCRT64 shortcut_launch instances may have no config loaded due to
  // insufficient permissions to create folder; port defaults will be acceptable.
  if (launch & 4) {
    // This is a relaunch as admin to start the service
    service_ctrl::start_service();
    return 0;
  }
  if (launch & 2) {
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
        return 0;
      }

      // Wait for the elevated process to finish starting the service
      WaitForSingleObject(shell_exec_info.hProcess, INFINITE);
      CloseHandle(shell_exec_info.hProcess);

      // Wait for the UI to be ready for connections
      service_ctrl::wait_for_ui_ready();
    }

    // Launch the web UI
    launch_ui();
    return 0;
  }
#endif

  auto log_deinit_guard = logging::init(config::sunshine.min_log_level, config::sunshine.log_file);
  rust_set_log_level(config::sunshine.min_log_level);
  if (!log_deinit_guard) {
    BOOST_LOG(error) << "Logging failed to initialize"sv;
  }

#ifdef WIN32
  // Own cleanup even for maintenance commands and early startup returns.
  // shutdown() is terminal and contains exceptions before logger teardown.
  auto restore_nvprefs = []() noexcept {
    nvprefs_instance.shutdown();
  };
  auto nvprefs_shutdown_guard = util::fail_guard(restore_nvprefs);
#endif

#ifdef _WIN32
  const auto app_user_model_id_status =
    SetCurrentProcessExplicitAppUserModelID(WIDEN_STRING_LITERAL(PROJECT_APP_USER_MODEL_ID));
  if (FAILED(app_user_model_id_status)) {
    BOOST_LOG(warning) << "Failed to set explicit AppUserModelID; Windows may reuse legacy notification branding"sv;
  }
#endif

#ifndef SUNSHINE_EXTERNAL_PROCESS
  // Setup third-party library logging
  logging::setup_av_logging(config::sunshine.min_log_level);
#endif

#ifdef __ANDROID__
  // Setup Android-specific logging
  logging::setup_android_logging();
#endif

  // logging can begin at this point
  // if anything is logged prior to this point, it will appear in stdout, but not in the log viewer in the UI
  // the version should be printed to the log before anything else
  BOOST_LOG(info) << PROJECT_NAME << " version: " << PROJECT_VERSION << " commit: " << PROJECT_VERSION_COMMIT;
#ifdef _WIN32
  const auto windows_version = platf::query_windows_version();
  BOOST_LOG(info) << "Windows version: product=" << windows_version.product_name
                  << ", display_version=" << windows_version.display_version
                  << ", build=" << windows_version.current_build;
  if (windows_version.build_number.has_value() && *windows_version.build_number < 22000) {
    BOOST_LOG(warning) << "Windows 10 detected; HDR will not work on the Sunshine Virtual Display.";
  }
#endif
  if (version_compare::is_prerelease_channel(PROJECT_VERSION)) {
    BOOST_LOG(info) << "Prerelease build detected; default min_log_level is debug unless overridden.";
  }
  BOOST_LOG(info) << "Effective min_log_level=" << config::sunshine.min_log_level;

  // Log publisher metadata
  log_publisher_data();

  rust_config_log_settings();

#ifdef _WIN32
  rust_state_repair_permissions(config::sunshine.config_file.c_str());
#endif

#ifdef _WIN32
  platf::frame_limiter_nvcp::restore_pending_overrides();
  rust_display_helper_init([] {
    if (!mail::man) return false;
    try {
      auto shutdown_event = mail::man->event<bool>(mail::shutdown);
      return shutdown_event && shutdown_event->peek();
    } catch (...) {
      return false;
    }
  });
  rust_display_host_init({
    .are_owners_clear = [] {
      return rtsp_stream::session_count_no_cleanup() == 0 &&
             !rtsp_stream::has_pending_launch_or_startup() &&
             stream::session::running_sessions.load(std::memory_order_acquire) == 0 &&
             stream::session::teardown_sessions.load(std::memory_order_acquire) == 0 &&
             !stream::session::has_capture_runtime_owner() &&
             rust_process_get_app_id() <= 0 &&
             !nvhttp::has_remote_role_owner() &&
             !rust_topology_has_live_owner();
    },
    .try_lock_lifecycle = [] {
      return nvhttp::stream_lifecycle_mutex().try_lock();
    },
    .unlock_lifecycle = [] {
      nvhttp::stream_lifecycle_mutex().unlock();
    },
    .is_streaming = [] {
      return stream::session::running_sessions.load(std::memory_order_acquire) != 0;
    },
    .has_sessions = [] {
      return rtsp_stream::session_count_no_cleanup() != 0;
    },
    .is_lock_screen_active = platf::is_lock_screen_active,
  });
  rust_display_request_init({
    .resolve_stable_device_id = [](const char *stable_id, const char *preferred_output, const char *client_name, void *context, rust_write_bytes_t write) {
      const auto id = VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId(stable_id, preferred_output, client_name, false);
      if (id) write(context, reinterpret_cast<const std::uint8_t *>(id->data()), id->size());
      return id.has_value();
    },
    .is_best_effort_refresh = [] {
      return config::frame_limiter.disable_vsync && (!platf::has_nvidia_gpu() || !platf::frame_limiter_nvcp::is_available());
    },
  });
  rust_sudovda_init({
    .set_driver_status = [](int status, int selection) {
      VDISPLAY::setVDisplayDriverStatus(static_cast<VDISPLAY::DRIVER_STATUS>(status), static_cast<VDISPLAY::DRIVER_SELECTION>(selection));
    },
    .get_driver_status = [] {
      return static_cast<int>(VDISPLAY::vDisplayDriverStatus.load(std::memory_order_acquire));
    },
    .apply_render_adapter = [](const char *context) {
      return VDISPLAY::applyConfiguredRenderAdapterPreference(context);
    },
    .get_scale_percent = [](std::uint32_t width, std::uint32_t height) {
      return VDISPLAY::effective_virtual_display_scale_percent(config::video.dd.virtual_display_scale_percent, width, height);
    },
  });
  const auto probe_guid = VDISPLAY::sharedVirtualDisplayGuid();
  rust_sunshine_init({
    .set_driver_status = [](int status, int selection) {
      VDISPLAY::setVDisplayDriverStatus(static_cast<VDISPLAY::DRIVER_STATUS>(status), static_cast<VDISPLAY::DRIVER_SELECTION>(selection));
    },
    .apply_render_adapter = [](const char *context) {
      return VDISPLAY::applyConfiguredRenderAdapterPreference(context);
    },
    .get_config = [] {
      return rust_sunshine_config_t {
        .permanent_count_configured = config::video.dd.virtual_display_permanent_count_configured,
        .permanent_count = static_cast<std::uint32_t>(std::clamp(config::video.dd.virtual_display_permanent_count, 0, config::SUNSHINE_VIRTUAL_DISPLAY_MAX_PERMANENT_COUNT)),
        .scale_percent = config::video.dd.virtual_display_scale_percent,
        .hdr_peak_nits = static_cast<std::uint32_t>(std::clamp(config::video.rtx_hdr.peak_brightness, 400, 2000)),
      };
    },
    .get_scale_percent = [](std::uint32_t width, std::uint32_t height) {
      return VDISPLAY::effective_virtual_display_scale_percent(config::video.dd.virtual_display_scale_percent, width, height);
    },
    .get_refresh_rates = [](const char *device_id, void *context, void (*write)(void *, std::uint32_t, std::uint32_t)) {
      const auto devices = display_helper_integration::enumerate_devices(display_device::DeviceEnumerationDetail::Full);
      if (!devices) return false;
      for (const auto &device : *devices) {
        if (!boost::iequals(device.m_device_id, device_id)) continue;
        for (const auto &rate : device.m_supported_refresh_rates) write(context, rate.m_numerator, rate.m_denominator);
        return true;
      }
      return false;
    },
    .watch_capture = [](const char *device_id) -> void * {
      return new std::shared_ptr(video::capture_recovery::observations().watch(std::vector<std::string> {device_id}));
    },
    .is_capture_observed = [](void *observation) {
      return (*static_cast<std::shared_ptr<video::capture_recovery::observation_t> *>(observation))->frame_observed.load(std::memory_order_acquire);
    },
    .release_capture = [](void *observation) {
      delete static_cast<std::shared_ptr<video::capture_recovery::observation_t> *>(observation);
    },
    .switch_display = [] {
      mail::man->event<int>(mail::switch_display)->raise(-1);
    },
  }, &probe_guid);
  rust_rtss_init([](rust_str_t cmd, rust_str_t working_dir) -> void * {
    std::error_code ec;
    STARTUPINFOEXW startup_info = platf::create_startup_info(nullptr, ec);
    if (ec) {
      BOOST_LOG(warning) << "Failed to allocate startup info for RTSS launch"sv;
      return nullptr;
    }
    startup_info.StartupInfo.dwFlags |= STARTF_USESHOWWINDOW;
    startup_info.StartupInfo.wShowWindow = SW_HIDE;
    PROCESS_INFORMATION process_info {};
    const bool launched = platf::launch_process_with_impersonation(
      true,
      {cmd.data, cmd.length},
      utf_utils::from_utf8({working_dir.data, working_dir.length}),
      EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW,
      startup_info,
      process_info,
      ec
    );
    if (startup_info.lpAttributeList) {
      platf::free_proc_thread_attr_list(startup_info.lpAttributeList);
    }
    if (!launched) {
      if (ec) {
        BOOST_LOG(warning) << "Failed to launch RTSS via impersonation: "sv << ec.message();
      } else {
        BOOST_LOG(warning) << "Failed to launch RTSS via impersonation"sv;
      }
      return nullptr;
    }
    CloseHandle(process_info.hThread);
    return process_info.hProcess;
  });
  rust_rtss_audit_pending_recovery();
#endif

  if (!config::sunshine.cmd.name.empty()) {
    auto fn = cmd_to_func.find(config::sunshine.cmd.name);
    if (fn == std::end(cmd_to_func)) {
      BOOST_LOG(fatal) << "Unknown command: "sv << config::sunshine.cmd.name;

      BOOST_LOG(info) << "Possible commands:"sv;
      for (auto &[key, _] : cmd_to_func) {
        BOOST_LOG(info) << '\t' << key;
      }

      return 7;
    }

    return fn->second(argv[0], config::sunshine.cmd.argc, config::sunshine.cmd.argv);
  }

  // Display configuration is managed by the external Windows helper; no in-process init.

  // Construct the process-owned shutdown deadline before the session monitor.
  // Its cleanup guard also runs on early startup returns, so it must be able
  // to bound that join as well as the ordinary shutdown path below.
  auto shutdown_event = mail::man->event<bool>(mail::shutdown);
  std::atomic_bool shutdown_signal_requested {false};
  shutdown_phase::tracker_t shutdown_phase_state;
  shutdown_deadline_t shutdown_deadline {&shutdown_signal_requested, supervised_machine_host, shutdown_phase_state};
  // Later guards drain stream/probe users first, including on startup returns.
  // Final Vulkan instance release must run before the owned deadline completes:
  // a vendor wait during static teardown would otherwise escape supervision.
  auto pyrowave_shutdown_guard = util::fail_guard([&shutdown_deadline, &shutdown_phase_state]() {
    shutdown_deadline.arm();
    shutdown_phase_state.set(shutdown_phase::phase_e::pyrowave_host_shutdown);
    pyrowave::host::shutdown();
  });

#ifdef __linux__
  std::atomic_bool termination_signal_monitor_stopping {false};
  std::atomic_bool termination_signal_monitor_finished {false};
  std::thread termination_signal_monitor;
  try {
    termination_signal_monitor = std::thread([&]() {
      int signal_number = 0;
      const int wait_error = sigwait(&termination_signal_set, &signal_number);
      if (wait_error != 0) {
        BOOST_LOG(error) << "Termination signal wait failed: " << std::strerror(wait_error);
        shutdown_event->raise(true);
        termination_signal_monitor_finished.store(true, std::memory_order_release);
        return;
      }
      if (termination_signal_monitor_stopping.load(std::memory_order_acquire)) {
        termination_signal_monitor_finished.store(true, std::memory_order_release);
        return;
      }
      shutdown_signal_requested.store(true, std::memory_order_relaxed);
      if (supervised_machine_host) {
        rust_linux_display_preserve_for_shutdown();
      }
      BOOST_LOG(info) << (signal_number == SIGINT ? "Interrupt handler called"sv : "Terminate handler called"sv);
      shutdown_event->raise(true);
  #if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
      if (config::sunshine.system_tray) {
        system_tray::end_tray();
      }
  #endif
      termination_signal_monitor_finished.store(true, std::memory_order_release);
    });
  } catch (const std::system_error &exception) {
    BOOST_LOG(error) << "Unable to create the termination signal monitor: " << exception.what();
    return 1;
  }
  auto stop_termination_signal_monitor = [&]() {
    if (!termination_signal_monitor.joinable()) {
      return;
    }
    termination_signal_monitor_stopping.store(true, std::memory_order_release);
    if (!termination_signal_monitor_finished.load(std::memory_order_acquire)) {
      const int wake_error = pthread_kill(termination_signal_monitor.native_handle(), SIGTERM);
      if (wake_error != 0 && wake_error != ESRCH) {
        BOOST_LOG(error) << "Unable to wake the termination signal monitor: " << std::strerror(wake_error);
      }
    }
    termination_signal_monitor.join();
  };
  auto termination_signal_monitor_guard = util::fail_guard(stop_termination_signal_monitor);
#endif

#ifdef WIN32
  // Modify relevant NVIDIA control panel settings if the system has corresponding gpu
  if (nvprefs_instance.load()) {
    // Restore global settings to the undo file left by improper termination of sunshine.exe
    nvprefs_instance.restore_from_and_delete_undo_file_if_exists();
    // Modify application settings for sunshine.exe
    nvprefs_instance.modify_application_profile();
    // Modify global settings, undo file is produced in the process to restore after improper termination
    nvprefs_instance.modify_global_profile();
    // Unload dynamic library to survive driver re-installation
    nvprefs_instance.unload();
  }

  // Wait as long as possible to terminate Sunshine.exe during logoff/shutdown
  SetProcessShutdownParameters(0x100, SHUTDOWN_NORETRY);

  // We must create a hidden window to receive shutdown notifications since we load gdi32.dll
  std::promise<HWND> session_monitor_hwnd_promise;
  auto session_monitor_hwnd_future = session_monitor_hwnd_promise.get_future().share();
  std::promise<DWORD> session_monitor_thread_id_promise;
  auto session_monitor_thread_id_future = session_monitor_thread_id_promise.get_future().share();
  std::promise<void> session_monitor_join_thread_promise;
  auto session_monitor_join_thread_future = session_monitor_join_thread_promise.get_future();

  std::thread session_monitor_thread([&]() {
    platf::set_thread_name("session_monitor");
    session_monitor_join_thread_promise.set_value_at_thread_exit();

    // Create a message queue immediately so shutdown can always fall back
    // to PostThreadMessage(WM_QUIT), even if window creation fails.
    MSG msg {};
    PeekMessage(&msg, nullptr, 0, 0, PM_NOREMOVE);
    session_monitor_thread_id_promise.set_value(GetCurrentThreadId());

    WNDCLASSA wnd_class {};
    wnd_class.lpszClassName = "SunshineSessionMonitorClass";
    wnd_class.lpfnWndProc = SessionMonitorWindowProc;
    if (!RegisterClassA(&wnd_class)) {
      session_monitor_hwnd_promise.set_value(nullptr);
      BOOST_LOG(error) << "Failed to register session monitor window class"sv << std::endl;
      return;
    }

    auto wnd = CreateWindowExA(
      0,
      wnd_class.lpszClassName,
      "Sunshine Session Monitor Window",
      0,
      CW_USEDEFAULT,
      CW_USEDEFAULT,
      CW_USEDEFAULT,
      CW_USEDEFAULT,
      nullptr,
      nullptr,
      nullptr,
      nullptr
    );

    session_monitor_hwnd_promise.set_value(wnd);

    if (!wnd) {
      BOOST_LOG(error) << "Failed to create session monitor window"sv << std::endl;
      return;
    }

    ShowWindow(wnd, SW_HIDE);

    // Run the message loop for our window
    while (GetMessage(&msg, nullptr, 0, 0) > 0) {
      TranslateMessage(&msg);
      DispatchMessage(&msg);
    }
  });

  auto shutdown_session_monitor = [&]() {
    if (!session_monitor_thread.joinable()) {
      return;
    }

    // This cleanup guard covers early returns before shutdown_event->view().
    // Arm the owned deadline before any potentially unbounded join so that a
    // pathological message loop cannot hang process teardown indefinitely.
    shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_window_future);
    shutdown_deadline.arm();

    auto request_session_monitor_shutdown = [&](bool force_quit_only) {
      if (!force_quit_only) {
        shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_window_future);
        if (session_monitor_hwnd_future.wait_for(1s) == std::future_status::ready) {
          if (HWND session_monitor_hwnd = session_monitor_hwnd_future.get()) {
            if (PostMessage(session_monitor_hwnd, WM_CLOSE, 0, 0)) {
              return true;
            }

            BOOST_LOG(warning) << "Failed to post WM_CLOSE to session monitor window: "sv << GetLastError();
          } else {
            BOOST_LOG(warning) << "Session monitor window was not created"sv;
          }
        } else {
          BOOST_LOG(warning) << "session_monitor_hwnd_future reached timeout";
        }
      }

      shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_thread_id_future);
      if (session_monitor_thread_id_future.wait_for(1s) != std::future_status::ready) {
        BOOST_LOG(warning) << "session_monitor_thread_id_future reached timeout";
        return false;
      }

      const DWORD session_monitor_thread_id = session_monitor_thread_id_future.get();
      if (!session_monitor_thread_id) {
        BOOST_LOG(warning) << "Session monitor thread id was not set"sv;
        return false;
      }

      if (PostThreadMessage(session_monitor_thread_id, WM_QUIT, 0, 0)) {
        return true;
      }

      BOOST_LOG(warning) << "Failed to post WM_QUIT to session monitor thread: "sv << GetLastError();
      return false;
    };

    request_session_monitor_shutdown(false);

    shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_join_wait);
    if (session_monitor_join_thread_future.wait_for(3s) == std::future_status::ready) {
      shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_join);
      session_monitor_thread.join();
      return;
    }

    BOOST_LOG(warning) << "session_monitor_join_thread_future reached timeout";
    request_session_monitor_shutdown(true);

    // This thread owns a window/message queue and may access logging and
    // process globals. It must never escape into CRT teardown. The shutdown
    // deadline is armed before the normal call site below, so an unexpected
    // stuck message loop is diagnosed instead of being detached unsafely.
    shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_force_quit_wait);
    if (session_monitor_join_thread_future.wait_for(5s) == std::future_status::ready) {
      shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_forced_join);
      session_monitor_thread.join();
    } else {
      BOOST_LOG(error) << "session_monitor_thread still running after forced WM_QUIT; waiting for owned thread exit";
      shutdown_phase_state.set(shutdown_phase::phase_e::session_monitor_forced_join);
      session_monitor_thread.join();
    }
  };

  auto session_monitor_join_thread_guard = util::fail_guard([&]() {
    shutdown_session_monitor();
  });

#endif

  task_pool.start(1);

#if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
  // Keep tray shutdown inside main's lifetime, including early startup returns.
  if (config::sunshine.system_tray) {
    system_tray::run_tray();
  }
#ifdef _WIN32
  auto tray_shutdown_guard = util::fail_guard([&shutdown_deadline]() {
    shutdown_deadline.arm();
    system_tray::end_tray();
  });
#endif
#endif

#ifndef __linux__
  // Other platforms retain their native signal/control handlers. Linux has
  // blocked these signals process-wide and consumes them synchronously above.
  on_signal(SIGINT, [&shutdown_signal_requested, shutdown_event]() {
    shutdown_signal_requested.store(true, std::memory_order_relaxed);
    BOOST_LOG(info) << "Interrupt handler called"sv;

    // Break out of the main loop
    shutdown_event->raise(true);
  #if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
    if (config::sunshine.system_tray) {
      system_tray::end_tray();
    }
  #endif
  });

  on_signal(SIGTERM, [&shutdown_signal_requested, shutdown_event]() {
    shutdown_signal_requested.store(true, std::memory_order_relaxed);
    BOOST_LOG(info) << "Terminate handler called"sv;

    // Break out of the main loop
    shutdown_event->raise(true);
  #if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
    if (config::sunshine.system_tray) {
      system_tray::end_tray();
    }
  #endif
  });
#endif

#ifdef _WIN32
  // Terminate gracefully on Windows when console window is closed
  SetConsoleCtrlHandler(ConsoleCtrlHandler, TRUE);
#endif

  confighttp::init();
  nvhttp::init_process();
  rust_process_refresh();

  // If any of the following fail, we log an error and continue event though sunshine will not function correctly.
  // This allows access to the UI to fix configuration problems or view the logs.

#ifdef _WIN32
  auto audio_restore_guard = util::fail_guard(rust_audio_stop_restore);
#endif
  auto platf_deinit_guard = platf::init();
  if (!platf_deinit_guard) {
    BOOST_LOG(error) << "Platform failed to initialize"sv;
  }

#ifdef _WIN32
  rust_display_start_restore_observer();
  auto orphan_recovery_monitor_guard = util::fail_guard([]() {
    rust_display_stop_restore_observer();
  });
#endif

#ifdef __linux__
  (void) rust_linux_display_initialize();
  auto linux_private_display_guard = util::fail_guard([supervised_machine_host]() {
    if (supervised_machine_host) {
      rust_linux_display_preserve_for_shutdown();
      rust_linux_display_shutdown_restore(false);
      return;
    }
    (void) rust_linux_display_revert();
    rust_linux_display_shutdown_restore(true);
  });
#endif

  // Steam's catalog can change while the server is running. The watcher is
  // started after logging/platform initialization and owns its shutdown
  // thread independently of the task pool.
  rust_steam_start();
  auto steam_autosync_guard = util::fail_guard([]() {
    rust_steam_stop();
  });
#ifdef __linux__
  rust_lutris_start();
  auto lutris_autosync_guard = util::fail_guard([]() {
    rust_lutris_stop();
  });
#endif

#ifdef _WIN32
  // Reconcile the Vulkan HDR implicit-layer registration with the configured preference. This makes
  // the Web UI toggle authoritative over the installer's unconditional registration and self-heals
  // when the installer's (now best-effort) registration was skipped or failed. Only attempt when
  // running as SYSTEM, since it writes HKLM; the call short-circuits when already in the desired state.
  if (platf::is_running_as_system()) {
    platf::set_vulkan_hdr_layer_enabled(config::video.dd.vulkan_hdr_layer);
  }
#endif

  auto host_stats_deinit_guard = host_stats::start();

  if (shutdown_event->peek()) {
    return lifetime::desired_exit_code;
  }

  rust_process_start();
  auto proc_deinit_guard = util::fail_guard(rust_process_stop);

  if (shutdown_event->peek()) {
    return lifetime::desired_exit_code;
  }

  reed_solomon_init();
  audio::init();
  auto input_deinit_guard = input::init();

  if (input::probe_gamepads()) {
    BOOST_LOG(warning) << "No gamepad input is available"sv;
  }

#ifdef _WIN32
  const auto has_startup_stream_activity = [] {
    return rtsp_stream::has_pending_launch_or_startup() ||
           rtsp_stream::session_count() != 0;
  };
#endif

#ifdef _WIN32
  bool startup_probe_succeeded = false;
#endif
  auto startup_probe = [&shutdown_event
#ifdef _WIN32
                        , &startup_probe_succeeded
                        , &has_startup_stream_activity
#endif
  ]() {
#ifdef _WIN32
    constexpr unsigned int max_startup_probe_attempts = 2;
    unsigned int attempts = 0;
    std::optional<LUID> required_adapter_luid;
    std::optional<video::encoder_probe_adapter_hint_lease_t> adapter_hint_lease;
    if (config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled) {
      const auto preferred_adapter = platf::resolve_preferred_render_adapter(
        config::video.adapter_name,
        config::video.adapter_pnp_id
      );
      if (preferred_adapter) {
        required_adapter_luid = *preferred_adapter.luid;
        adapter_hint_lease = video::set_pending_virtual_display_adapter_hint(*preferred_adapter.luid);
      }
    }
    auto clear_adapter_hint = util::fail_guard([&adapter_hint_lease]() {
      if (adapter_hint_lease) {
        (void) video::clear_pending_virtual_display_adapter_hint(*adapter_hint_lease);
      }
    });

    while (true) {
      const video::startup_encoder_probe_policy::state state {
        .cache_successful = video::has_successful_encoder_probe(),
        .stream_active = has_startup_stream_activity(),
        .shutting_down = shutdown_event->peek(),
        .attempts = attempts,
        .max_attempts = max_startup_probe_attempts,
      };
      if (state.cache_successful) {
        startup_probe_succeeded = true;
        BOOST_LOG(debug) << "Startup encoder probe skipped; a successful adapter-scoped cache already exists.";
        return;
      }
      if (!video::startup_encoder_probe_policy::should_probe(state)) {
        if (state.stream_active) {
          BOOST_LOG(debug) << "Startup encoder probe stopped; a streaming session owns the runtime lifecycle.";
        } else if (video::startup_encoder_probe_policy::terminal_failure(state)) {
          BOOST_LOG(error) << "Startup encoder probing reached its terminal retry limit without a successful cache.";
        }
        return;
      }

      VDISPLAY::ensure_display_result encoder_probe_display_result {};
      if (config::video.virtual_display_mode != config::video_t::virtual_display_mode_e::disabled) {
        encoder_probe_display_result = VDISPLAY::ensure_display(required_adapter_luid);
      }
      auto cleanup_encoder_probe_display = util::fail_guard([&encoder_probe_display_result]() {
        VDISPLAY::cleanup_ensure_display(encoder_probe_display_result);
      });
      if (required_adapter_luid && !encoder_probe_display_result.owns_temporary_probe_request()) {
        BOOST_LOG(warning)
          << "Startup could not acquire the temporary virtual-display lease; continuing with exact-adapter synthetic encoder validation.";
      } else if (encoder_probe_display_result.owns_temporary_probe_request() &&
                 !encoder_probe_display_result.ready_for_capture()) {
        BOOST_LOG(info)
          << "Startup temporary display is not published to capture yet; synthetic encoder validation does not wait for it.";
      }

      ++attempts;
      if (!video::probe_encoders()) {
        startup_probe_succeeded = true;
        BOOST_LOG(info) << "Startup encoder probe produced a successful adapter-scoped cache.";
        return;
      }

      const video::startup_encoder_probe_policy::state failed_state {
        .cache_successful = video::has_successful_encoder_probe(),
        .stream_active = has_startup_stream_activity(),
        .shutting_down = shutdown_event->peek(),
        .attempts = attempts,
        .max_attempts = max_startup_probe_attempts,
      };
      if (video::startup_encoder_probe_policy::should_probe(failed_state)) {
        BOOST_LOG(warning) << "Startup encoder probe failed; retrying without waiting for desktop publication (attempt "
                           << (attempts + 1) << '/' << max_startup_probe_attempts << ").";
        std::this_thread::sleep_for(250ms);
      }
    }
#else
    if (video::has_successful_encoder_probe()) {
      return;
    }
    if (video::probe_encoders()) {
      BOOST_LOG(error) << "Failed to probe encoders during startup.";
    }
#endif
  };

#ifdef _WIN32
  auto startup_display_recovery = [&shutdown_event, &has_startup_stream_activity]() {
    if (shutdown_event->peek() || has_startup_stream_activity() || VDISPLAY::has_retained_ensure_display()) {
      return;
    }
    const auto virtual_displays = VDISPLAY::enumerateVirtualDisplays();
    const bool has_active_virtual_display = std::any_of(
      virtual_displays.begin(),
      virtual_displays.end(),
      [](const VDISPLAY::VirtualDisplayInfo &info) {
        return info.is_active;
      }
    );
    if (!has_active_virtual_display || shutdown_event->peek() || has_startup_stream_activity() ||
        VDISPLAY::has_retained_ensure_display()) {
      return;
    }
    BOOST_LOG(warning) << "Startup detected active virtual display(s) with no active stream session; running cleanup.";
    (void) rust_display_cleanup("startup_recovery", config::video.dd.config_revert_on_disconnect, nullptr, false);
  };
#endif

  // Initialize session history in its own directory so database hardening never
  // touches the shared config root that also contains credentials/pairing state.
  {
    std::filesystem::path state_path {config::nvhttp.file_state.c_str()};
    const auto config_dir = state_path.parent_path();
    const auto history_dir = config_dir / "session_history";
    const auto history_db = history_dir / "session_history.db";

    // Best-effort alpha.1/alpha.2 migration: preserve any database that was
    // created in the shared config root before the storage was isolated.
    const auto legacy_history_db = config_dir / "session_history.db";
    auto move_if_needed = [](const std::filesystem::path &from, const std::filesystem::path &to) -> bool {
      std::error_code ec;
      const bool from_exists = std::filesystem::exists(from, ec);
      if (!from_exists || ec) {
        return false;
      }
      ec.clear();
      const bool to_exists = std::filesystem::exists(to, ec);
      if (to_exists || ec) {
        return false;
      }

      ec.clear();
      std::filesystem::create_directories(to.parent_path(), ec);
      if (ec) {
        BOOST_LOG(warning) << "session_history: failed to create isolated history directory "
                           << to.parent_path().string() << ": " << ec.message();
        return false;
      }

      std::filesystem::rename(from, to, ec);
      if (ec) {
        BOOST_LOG(warning) << "session_history: failed to move legacy database file "
                           << from.string() << " to " << to.string() << ": " << ec.message();
        return false;
      }

      return true;
    };
    const bool migrated_main_db = move_if_needed(legacy_history_db, history_db);
    if (migrated_main_db) {
      move_if_needed(legacy_history_db.string() + "-wal", history_db.string() + "-wal");
      move_if_needed(legacy_history_db.string() + "-shm", history_db.string() + "-shm");
    }

    session_history::init(history_db.string());
  }
  auto session_history_shutdown_guard = util::fail_guard([]() {
    session_history::shutdown();
  });

  if (http::init()) {
    BOOST_LOG(fatal) << "HTTP interface failed to initialize"sv;

#ifdef _WIN32
    BOOST_LOG(fatal) << "To relaunch Sunshine successfully, use the shortcut in the Start Menu. Do not run Sunshine.exe manually."sv;
    std::this_thread::sleep_for(10s);
#endif

    return -1;
  }

  std::thread configThread {confighttp::start};

  // Produce the capability cache before discovery can advertise the service
  // or GameStream discovery/launch can observe it. The config UI remains
  // available while the bounded synthetic probe runs.
  startup_probe();
  if (shutdown_event->peek()) {
    configThread.join();
    return lifetime::desired_exit_code;
  }

  rust_service_t mDNS;
  auto sync_mDNS = std::async(std::launch::async, [&mDNS]() {
    mDNS = discovery::publish_service();
  });

  rust_service_t upnp_unmap;
  auto sync_upnp = std::async(std::launch::async, [&upnp_unmap]() {
    upnp_unmap = discovery::map_ports();
  });

  if (shutdown_event->peek()) {
    configThread.join();
    return lifetime::desired_exit_code;
  }

#ifdef _WIN32
  // Windows a previous run left on a desk display that is gone now
  std::thread(rust_desk_rescue_windows).detach();
#endif
  std::thread httpThread {nvhttp::start};
  std::thread rtspThread {rtsp_stream::start};

#ifdef _WIN32
  // Stale-display cleanup is separate from encoder validation and therefore
  // runs only after the network listeners are available.
  if (startup_probe_succeeded) {
    startup_display_recovery();
  } else {
    BOOST_LOG(warning) << "Startup stale-display cleanup skipped because encoder validation did not produce a successful cache.";
  }
#endif

#ifdef _WIN32
  // If we're using the default port and GameStream is enabled, warn the user
  if (config::sunshine.port == 47989 && is_gamestream_enabled()) {
    BOOST_LOG(fatal) << "GameStream is still enabled in GeForce Experience! This *will* cause streaming problems with Sunshine!"sv;
    BOOST_LOG(fatal) << "Disable GameStream on the SHIELD tab in GeForce Experience or change the Port setting through the Sunshine configuration API."sv;
  }
#endif

  // Wait for shutdown
  shutdown_phase_state.set(shutdown_phase::phase_e::waiting_for_shutdown_event);
  shutdown_event->view();
#ifdef __linux__
  if (supervised_machine_host) {
    shutdown_phase_state.set(shutdown_phase::phase_e::linux_private_display_preserve);
    rust_linux_display_preserve_for_shutdown();
  }
  shutdown_phase_state.set(shutdown_phase::phase_e::termination_signal_monitor_stop);
  stop_termination_signal_monitor();
  termination_signal_monitor_guard.disable();
#endif
  // The signal handler only wakes main; start the owned watchdog here so it
  // never constructs threads or queues work from signal context.
  shutdown_deadline.arm();

#ifdef WIN32
  // Join the hidden shutdown-notification window while the deadline watchdog
  // is still armed. The guard remains for early-return paths only.
  shutdown_session_monitor();
  session_monitor_join_thread_guard.disable();
#endif

#ifdef _WIN32
  // Stop the owned lock-screen virtual-output worker before recovery workers
  // can publish more overrides. Both use configuration, the display helper,
  // and mail, all of which remain live until these joins complete.
  shutdown_phase_state.set(shutdown_phase::phase_e::deferred_virtual_output_shutdown);
  rust_config_stop_output_worker();
  shutdown_phase_state.set(shutdown_phase::phase_e::orphan_recovery_monitor_shutdown);
  rust_display_stop_restore_observer();
  orphan_recovery_monitor_guard.disable();
  shutdown_phase_state.set(shutdown_phase::phase_e::virtual_display_recovery_shutdown);
  VDISPLAY::request_virtual_display_recovery_shutdown();
  shutdown_phase_state.set(shutdown_phase::phase_e::deferred_virtual_output_worker_join);
  rust_config_join_output_worker();
  shutdown_phase_state.set(shutdown_phase::phase_e::virtual_display_recovery_monitor_join);
  VDISPLAY::join_virtual_display_recovery_monitors();
#endif

  shutdown_phase_state.set(shutdown_phase::phase_e::http_thread_join);
  httpThread.join();
  shutdown_phase_state.set(shutdown_phase::phase_e::config_thread_join);
  configThread.join();
  shutdown_phase_state.set(shutdown_phase::phase_e::rtsp_thread_join);
  rtspThread.join();

#ifdef __linux__
  shutdown_phase_state.set(shutdown_phase::phase_e::lutris_autosync_stop);
  rust_lutris_stop();
  lutris_autosync_guard.disable();
#endif
  shutdown_phase_state.set(shutdown_phase::phase_e::steam_autosync_stop);
  rust_steam_stop();
  steam_autosync_guard.disable();

#ifdef _WIN32
  // Full process shutdown cannot leave the paused-session watchdog running.
  // If it survives past main(), CRT teardown can fast-fail while the helper
  // watchdog thread is still unwinding.
  shutdown_phase_state.set(shutdown_phase::phase_e::display_helper_watchdog_stop);
  display_helper_integration::stop_watchdog(true);

  // The virtual display watchdog thread also lives in static storage.
  // Ensure it is joined before CRT on-exit handlers destroy the thread object.
  shutdown_phase_state.set(shutdown_phase::phase_e::retained_display_cleanup);
  VDISPLAY::cleanup_retained_ensure_display();
  shutdown_phase_state.set(shutdown_phase::phase_e::virtual_display_device_close);
  VDISPLAY::closeVDisplayDevice();
#endif

  shutdown_phase_state.set(shutdown_phase::phase_e::task_pool_stop);
  task_pool.stop();
  shutdown_phase_state.set(shutdown_phase::phase_e::task_pool_join);
  task_pool.join();

  // stop system tray
#if defined SUNSHINE_TRAY && SUNSHINE_TRAY >= 1
  shutdown_phase_state.set(shutdown_phase::phase_e::system_tray_stop);
  system_tray::end_tray();
#ifdef _WIN32
  tray_shutdown_guard.disable();
#endif
#endif

#ifdef WIN32
  // Restore global NVIDIA control panel settings
  shutdown_phase_state.set(shutdown_phase::phase_e::restore_nvprefs);
  restore_nvprefs();
  nvprefs_shutdown_guard.disable();

  rust_desk_release_work_areas();
#endif

  shutdown_phase_state.set(shutdown_phase::phase_e::session_history_shutdown);
  session_history::shutdown();
  session_history_shutdown_guard.disable();

  shutdown_phase_state.set(shutdown_phase::phase_e::main_cleanup_return);
  return lifetime::desired_exit_code;
}
