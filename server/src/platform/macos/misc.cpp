/**
 * @file src/platform/macos/misc.cpp
 * @brief The macOS platform services in front of the Rust ones.
 */
#include <cstdlib>
#include <pthread.h>
#include <sys/qos.h>

#include "src/entry_handler.h"
#include "src/managed_app_focus.h"
#include "src/platform/common.h"
#include "src/rust_macos.h"

namespace platf {
  std::unique_ptr<deinit_t> init() {
    return rust_macos_init() ? std::make_unique<deinit_t>() : nullptr;
  }

  std::filesystem::path appdata() {
    std::string path;
    rust_macos_get_appdata(&path, rust_write_string);
    return path;
  }

  std::string get_mac_address(const std::string_view &address) {
    std::string mac;
    rust_macos_get_mac_address(std::string {address}.c_str(), &mac, rust_write_string);
    return mac;
  }

  std::string get_host_name() {
    std::string name;
    rust_macos_get_host_name(&name, rust_write_string);
    return name;
  }

  void open_url(const std::string &url) {
    rust_macos_open_url(url.c_str());
  }

  void adjust_thread_priority(thread_priority_e priority) {
    static constexpr qos_class_t classes[] {QOS_CLASS_UTILITY, QOS_CLASS_DEFAULT, QOS_CLASS_USER_INITIATED, QOS_CLASS_USER_INTERACTIVE};
    // https://github.com/apple/darwin-libpthread/blob/main/include/sys/qos.h
    pthread_set_qos_class_self_np(classes[static_cast<int>(priority)], 0);
  }

  void set_thread_name(const std::string &name) {
    pthread_setname_np(name.c_str());
  }

  void enable_mouse_keys() {}

  void streaming_will_start() {}

  void streaming_will_stop() {}

  void restart() {
    // Gracefully clean up and restart ourselves instead of exiting
    std::atexit(rust_macos_restart);
    lifetime::exit_sunshine(0, true);
  }

  std::unique_ptr<deinit_t> enable_socket_qos(uintptr_t native_socket, boost::asio::ip::address &address, uint16_t, qos_data_type_e data_type, bool dscp_tagging) {
    struct qos_t: deinit_t {
      util::safe_ptr<rust_macos_qos_t, rust_macos_disable_socket_qos> qos;
    };

    auto result = std::make_unique<qos_t>();
    result->qos.reset(rust_macos_enable_socket_qos(static_cast<int>(native_socket), address.is_v6(), data_type == qos_data_type_e::video, dscp_tagging));
    return result;
  }

  std::unique_ptr<deinit_t> watch_host_cursor(std::function<void(host_cursor_t)>) {
    return nullptr;
  }

  std::string get_clipboard() {
    return {};
  }

  bool set_clipboard(const std::string &) {
    return false;
  }

  std::uint32_t get_clipboard_sequence() {
    return 0;
  }

  std::string get_clipboard_formats(std::size_t) {
    return {};
  }

  bool set_clipboard_formats(std::string_view) {
    return false;
  }
}  // namespace platf

namespace managed_app_focus {
  std::unique_ptr<session> start(const target &app, policy options) {
    struct macos_session_t: session {
      util::safe_ptr<rust_macos_focus_t, rust_macos_focus_stop> focus;
    };

    std::vector<rust_str_t> dirs;
    for (const auto &dir : app.install_dirs) {
      dirs.push_back({dir.native().data(), dir.native().size()});
    }
    auto result = std::make_unique<macos_session_t>();
    result->focus.reset(rust_macos_focus_start(dirs.data(), dirs.size(), options.attempts, options.timeout_secs, options.exit_on_first));
    return result;
  }
}  // namespace managed_app_focus
