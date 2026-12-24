/**
 * @file src/platform/macos/input.cpp
 * @brief The platform input interface in front of the Rust input.
 */
#include "src/config.h"
#include "src/display_device.h"
#include "src/logging.h"
#include "src/platform/common.h"
#include "src/rust_macos.h"

namespace platf {
  namespace {
    rust_macos_input_t *get(input_t &input) {
      return static_cast<rust_macos_input_t *>(input.get());
    }
  }  // namespace

  input_t input() {
    return input_t {rust_macos_input_new(config::get_active_output_name().c_str())};
  }

  void freeInput(void *input) {
    rust_macos_input_free(static_cast<rust_macos_input_t *>(input));
  }

  void keyboard_update(input_t &input, std::uint16_t modcode, bool release, std::uint8_t) {
    rust_macos_input_press_key(get(input), modcode, release);
  }

  void move_mouse(input_t &input, int delta_x, int delta_y) {
    rust_macos_input_move_mouse(get(input), delta_x, delta_y);
  }

  void abs_mouse(input_t &input, const touch_port_t &, float x, float y) {
    rust_macos_input_move_mouse_to(get(input), x, y);
  }

  void button_mouse(input_t &input, int button, bool release) {
    rust_macos_input_press_mouse(get(input), button, release);
  }

  void scroll(input_t &input, int distance) {
    rust_macos_input_scroll(get(input), distance, false);
  }

  void hscroll(input_t &input, int distance) {
    rust_macos_input_scroll(get(input), distance, true);
  }

  void unicode(input_t &, char *, int) {
    BOOST_LOG(info) << "unicode: Unicode input not yet implemented for MacOS."sv;
  }

  int alloc_gamepad(input_t &, const gamepad_id_t &, const gamepad_arrival_t &, feedback_queue_t) {
    BOOST_LOG(info) << "alloc_gamepad: Gamepad not yet implemented for MacOS."sv;
    return -1;
  }

  void free_gamepad(input_t &, int) {
    BOOST_LOG(info) << "free_gamepad: Gamepad not yet implemented for MacOS."sv;
  }

  void gamepad_update(input_t &, int, const gamepad_state_t &) {
    BOOST_LOG(info) << "gamepad: Gamepad not yet implemented for MacOS."sv;
  }

  std::unique_ptr<client_input_t> allocate_client_input_context(input_t &) {
    return nullptr;
  }

  void trackpad_update(client_input_t *, const trackpad_input_t &) {}

  void touch_update(client_input_t *, const touch_port_t &, const touch_input_t &) {}

  void pen_update(client_input_t *, const touch_port_t &, const pen_input_t &) {}

  void gamepad_touch(input_t &, const gamepad_touch_t &) {}

  void gamepad_motion(input_t &, const gamepad_motion_t &) {}

  void gamepad_battery(input_t &, const gamepad_battery_t &) {}

  void gamepad_attributes(input_t &, const steam_controller_attributes_t &) {}

  std::vector<supported_gamepad_t> &supported_gamepads(input_t *) {
    static std::vector gamepads {
      supported_gamepad_t {"", false, "gamepads.macos_not_implemented"}
    };

    return gamepads;
  }

  platform_caps::caps_t get_capabilities() {
    return 0;
  }
}  // namespace platf
