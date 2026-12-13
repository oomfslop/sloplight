#include "remote_session.h"

#include <mutex>

namespace remote_session {
  namespace {
    std::mutex monitor_runtime_hooks_mutex;
    monitor_runtime_hooks_t monitor_runtime_hooks;
    display_target::probe_t exact_target_probe;
  }

  bool joins_existing_game_output(
    const role_e role,
    const bool stream_active,
    const bool retained_output_ready,
    const bool exclusive_retained_owner
  ) {
    return role == role_e::game && (stream_active || (retained_output_ready && !exclusive_retained_owner));
  }

  bool is_secondary_game_client(const std::string_view app_owner_uuid, const std::string_view caller_uuid) {
    return !app_owner_uuid.empty() && app_owner_uuid != caller_uuid;
  }

  std::string_view stream_start_response_key(const bool launched_from_applist) {
    return launched_from_applist ? "gamesession" : "resume";
  }

  bool uses_audio(const role_e role, const bool mute_remote_monitor) {
    return role != role_e::input && !(role == role_e::monitor && mute_remote_monitor);
  }

  bool uses_host_audio(const role_e role) { return role == role_e::monitor; }

  bool disconnect_monitor_after_stream(
    const bool disconnect_on_stream_end,
    const bool disconnect_on_client_disconnect,
    const bool client_disconnected
  ) {
    return disconnect_on_stream_end || (disconnect_on_client_disconnect && client_disconnected);
  }

  capture_plan_t capture_plan(const role_e role, std::optional<std::string> output) {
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

  void register_monitor_runtime_hooks(monitor_runtime_hooks_t hooks) {
    std::lock_guard lock {monitor_runtime_hooks_mutex};
    monitor_runtime_hooks = std::move(hooks);
  }

  monitor_runtime_state_t activate_or_resume_monitor(const std::string_view client_uuid, const std::string_view client_label, const std::string_view requested_mode, const bool hdr_requested, const std::uint64_t generation) {
    std::function<monitor_runtime_state_t(std::string_view, std::string_view, std::string_view, bool, std::uint64_t)> activate;
    {
      std::lock_guard lock {monitor_runtime_hooks_mutex};
      activate = monitor_runtime_hooks.activate_or_resume;
    }
    return activate ? activate(client_uuid, client_label, requested_mode, hdr_requested, generation) : monitor_runtime_state_t {.retryable = true, .error = "Remote Monitor topology is not ready."};
  }

  void register_exact_target_probe(display_target::probe_t probe) {
    std::lock_guard lock {monitor_runtime_hooks_mutex};
    exact_target_probe = std::move(probe);
  }

  bool exact_target_still_valid(const std::shared_ptr<void> &hold) {
    display_target::probe_t probe;
    { std::lock_guard lock {monitor_runtime_hooks_mutex}; probe = exact_target_probe; }
    return display_target::leases().revalidate(hold, probe);
  }

  monitor_runtime_state_t borrow_monitor_target(const std::string_view client, const std::uint64_t generation, const display_target::descriptor_t &target, const display_target::mode_t mode, const std::optional<std::string> requested_output) {
#ifndef SUNSHINE_EXPERIMENTAL_TARGET_LEASES
    return {.error = "Exact target borrowing is an experimental private prototype and is disabled in this build.", .conflict = true};
#else
    display_target::probe_t probe;
    { std::lock_guard lock {monitor_runtime_hooks_mutex}; probe = exact_target_probe; }
    bool output_conflict = false;
    const auto checked_probe = [&](const display_target::descriptor_t &descriptor) -> std::optional<display_target::observation_t> {
      const auto observation = probe ? probe(descriptor) : std::nullopt;
      if (observation && requested_output && !requested_output->empty() && observation->capture_output != *requested_output) {
        output_conflict = true;
        return std::nullopt;
      }
      return observation;
    };
    auto result = display_target::leases().acquire(std::string {client}, generation, target, mode, checked_probe);
    if (output_conflict) result.error = "The paired-client output override conflicts with the retained exact target.";
    const bool accepted = bool(result);
    return {.accepted = accepted, .ready = bool(result), .output = result.output,
      .error = result.error, .hdr_enabled = mode.hdr, .target_hold = std::move(result.hold),
      .exact_target = std::move(result.target), .conflict = !accepted};
#endif
  }

  monitor_runtime_state_t monitor_runtime_snapshot(const std::string_view client_uuid, const std::uint64_t generation) {
    if (const auto borrowed = display_target::leases().snapshot(std::string {client_uuid}, generation))
      return {.accepted = true, .ready = true, .output = borrowed->output,
        .target_hold = borrowed->hold, .exact_target = borrowed->target};
    std::function<monitor_runtime_state_t(std::string_view, std::uint64_t)> snapshot;
    {
      std::lock_guard lock {monitor_runtime_hooks_mutex};
      snapshot = monitor_runtime_hooks.snapshot;
    }
    return snapshot ? snapshot(client_uuid, generation) : monitor_runtime_state_t {.retryable = true, .error = "Remote Monitor topology is not ready."};
  }

  bool release_monitor(const std::string_view client_uuid, const std::uint64_t generation, const std::string_view reason) {
    if (const auto handled = display_target::leases().release(std::string {client_uuid}, generation)) return *handled;
    std::function<bool(std::string_view, std::uint64_t, std::string_view)> release;
    {
      std::lock_guard lock {monitor_runtime_hooks_mutex};
      release = monitor_runtime_hooks.explicit_release;
    }
    return release && release(client_uuid, generation, reason);
  }

  void notify_monitor_transport_lost(const std::string_view client_uuid, const std::uint64_t generation) {
    std::function<void(std::string_view, std::uint64_t)> transport_lost;
    {
      std::lock_guard lock {monitor_runtime_hooks_mutex};
      transport_lost = monitor_runtime_hooks.transport_lost;
    }
    if (transport_lost) transport_lost(client_uuid, generation);
  }

  void notify_monitor_unpair(const std::string_view client_uuid) {
    display_target::leases().revoke(std::string {client_uuid});
    std::function<void(std::string_view)> unpair;
    {
      std::lock_guard lock {monitor_runtime_hooks_mutex};
      unpair = monitor_runtime_hooks.unpair;
    }
    if (unpair) unpair(client_uuid);
  }

  void notify_monitor_shutdown() {
    display_target::leases().shutdown();
    std::function<void()> shutdown;
    {
      std::lock_guard lock {monitor_runtime_hooks_mutex};
      shutdown = monitor_runtime_hooks.shutdown;
    }
    if (shutdown) shutdown();
  }
}
