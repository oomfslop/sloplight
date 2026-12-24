/**
 * @file src/platform/unix.cpp
 * @brief The system services in front of the Rust ones.
 */
#include <pthread.h>

#include "src/entry_handler.h"
#include "src/platform/common.h"
#include "src/rust_input.h"
#include "src/rust_platform.h"

namespace platf {
  std::unique_ptr<deinit_t> init() {
    return rust_platform_init() ? std::make_unique<deinit_t>() : nullptr;
  }

  std::filesystem::path appdata() {
    std::string path;
    rust_platform_get_appdata(&path, rust_write_string);
    return path;
  }

  std::string get_host_name() {
    std::string name;
    rust_platform_get_host_name(&name, rust_write_string);
    return name;
  }

  void open_url(const std::string &url) {
    rust_platform_open_url(url.c_str());
  }

  void set_thread_name(const std::string &name) {
#ifdef __APPLE__
    pthread_setname_np(name.c_str());
#else
    pthread_setname_np(pthread_self(), name.c_str());
#endif
  }

  std::vector<supported_gamepad_t> &supported_gamepads(input_t *) {
    static std::vector<supported_gamepad_t> gamepads {
#ifdef __APPLE__
      {"", false, "gamepads.macos_not_implemented"},
#else
      {"auto", false, ""},
      {"xone", false, ""},
      {"ds4", false, ""},
      {"ds5", false, ""},
      {"switch", false, ""},
#endif
    };
    return gamepads;
  }

  platform_caps::caps_t get_capabilities() {
    return rust_input_get_capabilities();
  }

  void restart() {
    // Gracefully clean up and restart ourselves instead of exiting
    rust_platform_restart_on_exit();
    lifetime::exit_sunshine(0, true);
  }
}  // namespace platf
