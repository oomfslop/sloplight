#pragma once

#include "virtual_display_capacity.h"

#include <cstdint>
#include <optional>
#include <string>
#include <utility>

namespace remote_session {
  inline constexpr std::size_t max_client_vdds = virtual_display_capacity::max_clients;

  // The values cross the Rust boundary
  enum class role_e : std::uint8_t { none, input, monitor, game };

  enum class capture_source_e : std::uint8_t { active_output, exact_output, synthetic_black, invalid };

  struct capture_plan_t {
    capture_source_e source {capture_source_e::active_output};
    std::optional<std::string> output;
  };

  inline bool uses_audio(const role_e role, const bool mute_remote_monitor) {
    return role != role_e::input && !(role == role_e::monitor && mute_remote_monitor);
  }

  inline bool disconnect_monitor_after_stream(
    const bool disconnect_on_stream_end,
    const bool disconnect_on_client_disconnect,
    const bool client_disconnected
  ) {
    return disconnect_on_stream_end || (disconnect_on_client_disconnect && client_disconnected);
  }

  inline capture_plan_t capture_plan(const role_e role, std::optional<std::string> output) {
    if (role == role_e::input) {
      return {.source = capture_source_e::synthetic_black};
    }
    if (role == role_e::monitor) {
      if (!output || output->empty()) {
        return {.source = capture_source_e::invalid};
      }
      return {.source = capture_source_e::exact_output, .output = std::move(output)};
    }
    return {.source = capture_source_e::active_output};
  }
}
