/**
 * @file src/input.cpp
 * @brief The platform input behind the Rust input handling.
 */
// standard includes
#include <algorithm>
#include <chrono>
#include <string>

// local includes
#include "globals.h"
#include "input.h"
#include "rust_desk.h"
#include "video.h"

namespace input {
  namespace {
    platf::input_t platf_input;

    struct context_t {
      safe::mail_raw_t::event_t<touch_port_t> touch_port_event;
      platf::feedback_queue_t feedback_queue;
      std::unique_ptr<platf::client_input_t> client;
      touch_port_t port {};
      rust_input_geometry_t geometry {};
    };

    platf::touch_port_t make_platform_port(const rust_input_viewport_t *viewport) {
      return {viewport->offset_x, viewport->offset_y, viewport->width, viewport->height, 0, 0, std::string(viewport->output_name.data, viewport->output_name.length)};
    }

    const rust_input_platform_t platform {
      .run = [](void (*task)(void *), void *task_context, std::int64_t delay_us) {
        if (delay_us == 0) {
          task_pool.push(task, task_context);
        } else {
          task_pool.pushDelayed(task, std::chrono::microseconds(delay_us), task_context);
        }
      },
      .move_mouse = [](int delta_x, int delta_y) {
        platf::move_mouse(platf_input, delta_x, delta_y);
      },
      .move_mouse_to = [](const rust_input_viewport_t *viewport, float x, float y) {
        int shift_x = 0, shift_y = 0;
#ifdef _WIN32
        // A desk's secure-desktop prompt is drawn elsewhere than it is
        rust_desk_get_pointer_shift(&shift_x, &shift_y);
#endif
        platf::abs_mouse(platf_input, {viewport->offset_x + shift_x, viewport->offset_y + shift_y, viewport->width, viewport->height}, x, y);
      },
      .press_mouse = [](int button, bool release) {
        platf::button_mouse(platf_input, button, release);
      },
      .scroll = [](int distance, bool horizontal) {
        horizontal ? platf::hscroll(platf_input, distance) : platf::scroll(platf_input, distance);
      },
      .requires_scroll_ticks = [] {
#ifdef _WIN32
        return platf::mouse_requires_scroll_ticks(platf_input);
#else
        return false;
#endif
      },
      .press_key = [](std::uint16_t key, bool release, std::uint8_t flags) {
        platf::keyboard_update(platf_input, key, release, flags);
      },
      .repeats_key_natively = [](std::uint16_t key) {
#ifdef _WIN32
        return platf::keyboard_uses_native_repeat(platf_input, key);
#else
        return false;
#endif
      },
      .type_text = [](const std::uint8_t *text, std::size_t length) {
        std::string utf8(reinterpret_cast<const char *>(text), length);
        platf::unicode(platf_input, utf8.data(), static_cast<int>(utf8.size()));
      },
      .switch_display = [](int index) {
        mail::man->event<int>(mail::switch_display)->raise(index);
      },
      .toggle_cursor = [] {
        display_cursor = !display_cursor;
        video::add_cursor_hide_request(0);
      },
      .create_gamepad = [](void *context, int id, std::uint8_t controller, std::uint8_t type, std::uint16_t capabilities, std::uint32_t supported_buttons, bool persist, std::uint64_t speaker_owner) {
        return !platf::alloc_gamepad(platf_input, {id, controller}, {type, capabilities, supported_buttons, persist, speaker_owner}, static_cast<context_t *>(context)->feedback_queue);
      },
      .update_gamepad = [](int id, const rust_gamepad_state_t *state) {
        platf::gamepad_update(platf_input, id, {state->buttons, state->left_trigger, state->right_trigger, state->left_stick_x, state->left_stick_y, state->right_stick_x, state->right_stick_y});
      },
      .remove_gamepad = [](int id) {
        platf::free_gamepad(platf_input, id);
      },
      .touch_gamepad = [](int id, std::uint8_t controller, std::uint8_t event_type, std::uint32_t pointer_id, float x, float y, float pressure, std::uint8_t touchpad) {
        platf::gamepad_touch(platf_input, {{id, controller}, event_type, pointer_id, x, y, pressure, touchpad});
      },
      .move_gamepad = [](int id, std::uint8_t controller, std::uint8_t motion_type, float x, float y, float z) {
        platf::gamepad_motion(platf_input, {{id, controller}, motion_type, x, y, z});
      },
      .report_gamepad_battery = [](int id, std::uint8_t controller, std::uint8_t state, std::uint8_t percentage) {
        platf::gamepad_battery(platf_input, {{id, controller}, state, percentage});
      },
      .set_gamepad_attributes = [](const rust_steam_attributes_t *a) {
        platf::steam_controller_attributes_t attributes {{a->id, a->controller}, a->transport, a->valid_mask, a->firmware_build_time, a->bootloader_build_time, a->board_revision, a->capabilities, a->radio_firmware_build_time, a->dongle_firmware_build_time};
        std::copy_n(a->build_id, attributes.build_id.size(), attributes.build_id.begin());
        std::copy_n(a->unit_serial, attributes.unit_serial.size(), attributes.unit_serial.begin());
        std::copy_n(a->board_serial, attributes.board_serial.size(), attributes.board_serial.begin());
        platf::gamepad_attributes(platf_input, attributes);
      },
      .touch = [](void *context, bool pen, const rust_input_viewport_t *viewport, const rust_input_contact_t *c) {
        auto client = static_cast<context_t *>(context)->client.get();
        if (pen) {
          platf::pen_update(client, make_platform_port(viewport), {c->event_type, c->tool_type, c->pen_buttons, c->tilt, c->rotation, c->x, c->y, c->pressure, c->contact_area_major, c->contact_area_minor});
        } else {
          platf::touch_update(client, make_platform_port(viewport), {c->event_type, c->rotation, c->pointer_id, c->x, c->y, c->pressure, c->contact_area_major, c->contact_area_minor});
        }
      },
      .trackpad = [](void *context, const rust_trackpad_t *t) {
        platf::trackpad_input_t trackpad {.count = t->count, .width = t->width, .height = t->height, .timestamp = t->timestamp};
        for (std::uint8_t i = 0; i < t->count; ++i) {
          trackpad.contacts[i] = {t->contacts[i].id, t->contacts[i].x, t->contacts[i].y};
        }
        platf::trackpad_update(static_cast<context_t *>(context)->client.get(), trackpad);
      },
      .view_geometry = [](void *context, std::uint64_t *generation) -> const rust_input_geometry_t * {
        auto &c = *static_cast<context_t *>(context);
        const auto latest = c.touch_port_event->view_if_newer(*generation);
        if (!latest) {
          return nullptr;
        }
        c.port = *latest;
        const auto &p = c.port;
        c.geometry = {p.offset_x, p.offset_y, p.width, p.height, p.env_width, p.env_height, p.env_logical_width, p.env_logical_height, p.client_offsetX, p.client_offsetY, p.scalar_inv, p.scalar_tpcoords, p.capture_generation, p.geometry_sequence, p.geometry_valid, {p.output_name.data(), p.output_name.size()}};
        return &c.geometry;
      },
      .free_context = [](void *context) {
        delete static_cast<context_t *>(context);
      },
    };

    class deinit_t: public platf::deinit_t {
    public:
      ~deinit_t() override {
        platf_input.reset();
      }
    };
  }  // namespace

  std::unique_ptr<platf::deinit_t> init() {
    platf_input = platf::input();
    rust_input_init(&platform);
    return std::make_unique<deinit_t>();
  }

  bool probe_gamepads() {
    // Backends take the raw input behind the handle
    for (auto &gamepad : platf::supported_gamepads(static_cast<platf::input_t *>(platf_input.get()))) {
      if (gamepad.is_enabled && gamepad.name != "auto") {
        return false;
      }
    }
    return true;
  }

  input_t alloc(safe::mail_t mail, guide_button_config_t guide_button, bool persist_gamepads) {
    auto context = new context_t {
      mail->event<touch_port_t>(mail::touch_port),
      mail->queue<platf::gamepad_feedback_msg_t>(mail::gamepad_feedback, platf::GAMEPAD_FEEDBACK_QUEUE_CAPACITY, false),
      platf::allocate_client_input_context(platf_input),
    };
    return input_t {rust_input_new(context, guide_button.key, guide_button.controller, persist_gamepads)};
  }
}  // namespace input
