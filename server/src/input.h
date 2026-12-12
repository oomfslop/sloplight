/**
 * @file src/input.h
 * @brief The platform input behind the Rust input handling (rust_input_*).
 */
#pragma once

// standard includes
#include <cstdint>
#include <memory>

// local includes
#include "input_session_config.h"
#include "platform/common.h"
#include "rust.h"
#include "thread_safe.h"

namespace input {
  using input_t = std::unique_ptr<rust_input_t, rust_input_deleter_t>;

  [[nodiscard]] std::unique_ptr<platf::deinit_t> init();

  bool probe_gamepads();

  input_t alloc(safe::mail_t mail, guide_button_config_t guide_button, bool persist_gamepads = false);

  struct touch_port_t: public platf::touch_port_t {
    int env_width;
    int env_height;

    // Offset x and y coordinates of the client
    float client_offsetX;
    float client_offsetY;

    float scalar_inv;
    float scalar_tpcoords;

    int env_logical_width;
    int env_logical_height;

    std::uint64_t capture_generation = 0;
    std::uint64_t geometry_sequence = 0;
    bool geometry_valid = true;
    platf::input_geometry_target_identity_t geometry_target;
  };
}  // namespace input
