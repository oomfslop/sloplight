#pragma once

#include <cstddef>
#include <cstdint>
#include <functional>
#include <optional>
#include <string_view>
#include <utility>

namespace VDISPLAY::policy {
  inline constexpr std::string_view ensure_display_stable_id = "sunshine-ensure";
  constexpr bool should_ensure_probe_display(const bool session_uses_virtual_display) noexcept {
    return !session_uses_virtual_display;
  }

  constexpr bool should_prepare_display_for_new_session(const bool no_active_sessions) noexcept {
    return no_active_sessions;
  }

  constexpr bool should_rearm_retained_game_output_recovery(
    const bool no_active_sessions,
    const bool retained_output_ready,
    const bool secondary_game_client,
    const bool active_app,
    const std::uint64_t normal_identity_token,
    const std::string_view normal_identity_owner
  ) noexcept {
    return no_active_sessions &&
           retained_output_ready &&
           !secondary_game_client &&
           active_app &&
           normal_identity_token != 0 &&
           !normal_identity_owner.empty();
  }

  // A paused stream cancels crash recovery while no capture owns the display.
  // Retained-display Resume stages a fresh worker with its session snapshot,
  // then publishes it only after RTSP accepts the pending capture owner. This
  // keeps failed Resume requests idle and closes the cancel/rearm handoff race.
  enum class retained_resume_reuse_path_e : std::uint8_t {
    prepared_existing_display,
    capture_ready_output,
  };

  class retained_resume_recovery_rearm_t {
  public:
    retained_resume_recovery_rearm_t() = default;
    retained_resume_recovery_rearm_t(const retained_resume_recovery_rearm_t &) = delete;
    retained_resume_recovery_rearm_t &operator=(const retained_resume_recovery_rearm_t &) = delete;
    retained_resume_recovery_rearm_t(retained_resume_recovery_rearm_t &&) = default;
    retained_resume_recovery_rearm_t &operator=(retained_resume_recovery_rearm_t &&) = default;

    void stage(const retained_resume_reuse_path_e path, std::function<void()> action) {
      path_ = path;
      action_ = std::move(action);
    }

    [[nodiscard]] bool pending() const noexcept {
      return static_cast<bool>(action_);
    }

    [[nodiscard]] std::optional<retained_resume_reuse_path_e> path() const noexcept {
      return path_;
    }

    template <typename Admission>
    bool admit_and_commit(Admission &&admission) {
      if (!std::invoke(std::forward<Admission>(admission))) {
        action_ = {};
        path_.reset();
        return false;
      }
      auto action = std::move(action_);
      action_ = {};
      path_.reset();
      if (action) {
        action();
      }
      return true;
    }

  private:
    std::optional<retained_resume_reuse_path_e> path_;
    std::function<void()> action_;
  };

  constexpr bool allow_generic_resume_fallback() noexcept {
    return false;
  }

  constexpr char ascii_lower(const char value) noexcept {
    return value >= 'A' && value <= 'Z' ? static_cast<char>(value + ('a' - 'A')) : value;
  }

  constexpr bool equals_ascii_ci(const std::string_view lhs, const std::string_view rhs) noexcept {
    if (lhs.size() != rhs.size()) {
      return false;
    }
    for (std::size_t index = 0; index < lhs.size(); ++index) {
      if (ascii_lower(lhs[index]) != ascii_lower(rhs[index])) {
        return false;
      }
    }
    return true;
  }

  constexpr bool is_virtual_display_selection(
    const std::string_view value,
    const bool accept_sudovda_alias
  ) noexcept {
    return equals_ascii_ci(value, "sunshine:virtual_display") ||
           (accept_sudovda_alias && equals_ascii_ci(value, "sunshine:sudovda_virtual_display"));
  }

}  // namespace VDISPLAY::policy
