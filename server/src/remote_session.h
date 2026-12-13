#pragma once

#include "virtual_display_capacity.h"
#include "display_target_lease.h"

#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <string>
#include <string_view>

namespace remote_session {
  inline constexpr std::size_t max_client_vdds = virtual_display_capacity::max_clients;

  // The values cross the Rust boundary, which owns owners, confirmations and the synthetic controls
  enum class role_e : std::uint8_t { none, input, monitor, game };
  enum class control_e : std::uint8_t { none, resume, disconnect_monitor, disconnect_input, terminate, monitor, input, running_game };

  struct monitor_runtime_state_t {
    bool accepted {};
    bool ready {};
    bool retryable {};
    std::string output;
    std::string error;
    bool hdr_enabled = false;
    std::shared_ptr<void> target_hold;
    std::optional<display_target::descriptor_t> exact_target;
    bool conflict = false;
  };

  struct monitor_runtime_hooks_t {
    std::function<monitor_runtime_state_t(std::string_view client_uuid, std::string_view client_label, std::string_view requested_mode, bool hdr_requested, std::uint64_t generation)> activate_or_resume;
    std::function<monitor_runtime_state_t(std::string_view client_uuid, std::uint64_t generation)> snapshot;
    std::function<bool(std::string_view client_uuid, std::uint64_t generation, std::string_view reason)> explicit_release;
    std::function<void(std::string_view client_uuid, std::uint64_t generation)> transport_lost;
    std::function<void(std::string_view client_uuid)> unpair;
    std::function<void()> shutdown;
  };

  enum class capture_source_e : std::uint8_t { active_output, exact_output, synthetic_black, invalid };

  struct capture_plan_t {
    capture_source_e source {capture_source_e::active_output};
    std::optional<std::string> output;
  };

  /** An exclusively verified retained owner may prepare its output; live and peer captures always join. */
  [[nodiscard]] bool joins_existing_game_output(
    role_e role,
    bool stream_active,
    bool retained_output_ready = false,
    bool exclusive_retained_owner = false
  );
  [[nodiscard]] bool is_secondary_game_client(std::string_view app_owner_uuid, std::string_view caller_uuid);
  [[nodiscard]] std::string_view stream_start_response_key(bool launched_from_applist);
  [[nodiscard]] bool uses_audio(role_e role, bool mute_remote_monitor);
  // Remote Monitor keeps host playback enabled independently of the client's
  // localAudioPlayMode request. remote_monitor_mute_audio separately controls
  // whether the monitor receives an audio stream at all.
  [[nodiscard]] bool uses_host_audio(role_e role);
  [[nodiscard]] bool disconnect_monitor_after_stream(bool disconnect_on_stream_end, bool disconnect_on_client_disconnect, bool client_disconnected);
  [[nodiscard]] capture_plan_t capture_plan(role_e role, std::optional<std::string> output = std::nullopt);

  void register_monitor_runtime_hooks(monitor_runtime_hooks_t hooks);
  void register_exact_target_probe(display_target::probe_t probe);
  bool exact_target_still_valid(const std::shared_ptr<void> &hold);
  monitor_runtime_state_t borrow_monitor_target(std::string_view client, std::uint64_t generation, const display_target::descriptor_t &target, display_target::mode_t mode, std::optional<std::string> requested_output = {});
  [[nodiscard]] monitor_runtime_state_t activate_or_resume_monitor(std::string_view client_uuid, std::string_view client_label, std::string_view requested_mode, bool hdr_requested, std::uint64_t generation);
  [[nodiscard]] monitor_runtime_state_t monitor_runtime_snapshot(std::string_view client_uuid, std::uint64_t generation);
  [[nodiscard]] bool release_monitor(std::string_view client_uuid, std::uint64_t generation, std::string_view reason);
  void notify_monitor_transport_lost(std::string_view client_uuid, std::uint64_t generation);
  void notify_monitor_unpair(std::string_view client_uuid);
  void notify_monitor_shutdown();
}
