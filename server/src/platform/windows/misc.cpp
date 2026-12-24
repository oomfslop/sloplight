/**
 * @file src/platform/windows/misc.cpp
 * @brief Miscellaneous definitions for Windows.
 */
#include <filesystem>
#include <memory>
#include <string>
#include <vector>

#include "src/entry_handler.h"
#include "src/logging.h"
#include "src/platform/common.h"
#include "src/rust_audio.h"
#include "src/rust_input.h"
#include "src/rust_win_capture.h"
#include "src/rust_win_platform.h"

#include <Windows.h>
#include <objbase.h>

namespace platf {
  std::filesystem::path appdata() {
    WCHAR sunshine_path[MAX_PATH];
    GetModuleFileNameW(nullptr, sunshine_path, _countof(sunshine_path));
    return std::filesystem::path {sunshine_path}.remove_filename() / L"config";
  }

  std::vector<supported_gamepad_t> &supported_gamepads(input_t *) {
    static std::vector<supported_gamepad_t> names;
    if (names.empty()) {
      for (const auto name : {"auto", "x360", "ds4", "vhf", "vhf_xbox", "vhf_xbox_one", "vhf_ds4", "vhf_ds5", "usbip_ds5", "vhf_switch", "vhf_steam"}) {
        names.push_back({name, false, ""});
      }
    }
    return names;
  }

  platform_caps::caps_t get_capabilities() {
    return rust_input_get_capabilities();
  }

  void open_url(const std::string &url) {
    rust_open_url(url.c_str());
  }

  void set_thread_name(const std::string &name) {
    const HRESULT hr = SetThreadDescription(GetCurrentThread(), std::filesystem::path {name}.c_str());
    if (FAILED(hr)) {
      BOOST_LOG(error) << "SetThreadDescription failed: " << hr;
    }
  }

  void restart() {
    rust_win_restart_on_exit();
    // We use an async exit call here because we can't block the HTTP thread or we'll hang shutdown.
    lifetime::exit_sunshine(0, true);
  }

  std::string get_host_name() {
    std::string name;
    rust_win_get_host_name(&name, rust_write_string);
    return name;
  }

  std::unique_ptr<deinit_t> init() {
    class platform_t: public deinit_t {
    public:
      platform_t() {
        CoInitializeEx(nullptr, COINIT_MULTITHREADED | COINIT_SPEED_OVER_MEMORY);
        rust_audio_recover();
      }

      ~platform_t() override {
        CoUninitialize();
      }
    };

    if (!rust_win_capture_init(SUNSHINE_ASSETS_DIR "/shaders/directx")) {
      return nullptr;
    }
    return std::make_unique<platform_t>();
  }
}  // namespace platf
