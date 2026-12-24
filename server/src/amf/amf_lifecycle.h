/**
 * @file src/amf/amf_lifecycle.h
 * @brief Small, driver-independent AMF lifecycle primitives.
 *
 * These helpers intentionally contain no AMF or D3D types. They fence and bound the
 * initialization and teardown of encoder sessions; tests can therefore exercise
 * the same state transitions with a fake AMF implementation.
 */
#pragma once

#include "amf_initialization_policy.h"

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <cstddef>
#include <future>
#include <mutex>
#include <optional>
#include <string_view>
#include <thread>
#include <utility>

namespace amf::lifecycle {

  /**
   * @brief Outcome of an attempt to acquire the process-wide AMF teardown fence.
   *
   * `quarantined` and `contended` are failures for very different reasons and
   * must not be collapsed. Under `quarantined` the runtime has an abandoned
   * vendor call and re-entering it can hang or crash, so leaking the session is
   * the lesser evil. Under `contended` nothing is wrong with the runtime at all
   * — another session's initialization or teardown simply still held the fence
   * when this caller's deadline expired — and leaking there permanently strands
   * an AMF hardware encode session, its D3D11 device, its input-surface ring and
   * its output-pump thread.
   */
  enum class teardown_admission_e {
    granted,      ///< Fence acquired; the caller owes a matching finish_teardown().
    quarantined,  ///< The AMD runtime has an abandoned vendor call; never re-enter it.
    contended,    ///< The fence was still held by a healthy peer at the deadline.
  };

  class native_runtime_gate_t {
  public:
    template<typename Rep, typename Period>
    bool begin_initialization_for(const std::chrono::duration<Rep, Period> &timeout) {
      std::unique_lock lock(mutex);
      if (!state_changed.wait_for(lock, timeout, [&]() {
            return quarantined || (!initialization_in_progress &&
                                   pending_teardowns == 0 &&
                                   teardowns_in_progress == 0);
          }) || quarantined) {
        return false;
      }
      initialization_in_progress = true;
      return true;
    }

    bool try_begin_initialization() {
      return begin_initialization_for(std::chrono::steady_clock::duration::zero());
    }

    bool finish_initialization() {
      std::lock_guard lock(mutex);
      const bool publish = initialization_in_progress && !quarantined && teardowns_in_progress == 0;
      initialization_in_progress = false;
      state_changed.notify_all();
      return publish;
    }

    void cancel_initialization() {
      std::lock_guard lock(mutex);
      initialization_in_progress = false;
      state_changed.notify_all();
    }

    void quarantine_initialization() {
      std::lock_guard lock(mutex);
      quarantined = true;
      state_changed.notify_all();
    }

    template<typename Clock, typename Duration>
    teardown_admission_e begin_teardown_until(const std::chrono::time_point<Clock, Duration> &deadline) {
      std::unique_lock lock(mutex);
      ++pending_teardowns;
      const bool available = state_changed.wait_until(lock, deadline, [&]() {
        return quarantined || (!initialization_in_progress && teardowns_in_progress == 0);
      });
      --pending_teardowns;
      if (quarantined) {
        state_changed.notify_all();
        return teardown_admission_e::quarantined;
      }
      if (!available) {
        // A healthy peer still owns the fence. This is NOT an abandoned vendor
        // call, and callers must not treat it as one: the session waiting here
        // is intact and destroying it is still both possible and necessary.
        state_changed.notify_all();
        return teardown_admission_e::contended;
      }
      ++teardowns_in_progress;
      return teardown_admission_e::granted;
    }

    bool begin_teardown() {
      return begin_teardown_until(std::chrono::steady_clock::time_point::max()) ==
             teardown_admission_e::granted;
    }

    void finish_teardown(bool completed) {
      std::lock_guard lock(mutex);
      if (completed && teardowns_in_progress != 0) {
        --teardowns_in_progress;
      }
      if (!completed) {
        // The owning worker may still be executing vendor code after its
        // watchdog expires. Keep the teardown fence occupied until process
        // restart as well as quarantining new initialization; decrementing here
        // would permit another teardown to overlap the abandoned call.
        quarantined = true;
      }
      state_changed.notify_all();
    }

    bool is_quarantined() const {
      std::lock_guard lock(mutex);
      return quarantined;
    }

    bool runtime_is_idle() const {
      std::lock_guard lock(mutex);
      return !quarantined && !initialization_in_progress &&
             pending_teardowns == 0 && teardowns_in_progress == 0;
    }

    bool operation_in_progress() const {
      std::lock_guard lock(mutex);
      return initialization_in_progress || pending_teardowns != 0 || teardowns_in_progress != 0;
    }

  private:
    mutable std::mutex mutex;
    std::condition_variable state_changed;
    bool quarantined = false;
    bool initialization_in_progress = false;
    std::size_t pending_teardowns = 0;
    std::size_t teardowns_in_progress = 0;
  };

  // A timeout-safe, two-party ownership transfer. The producing worker cannot
  // exit after publishing until the caller explicitly accepts or abandons the
  // value. Consequently a timeout always leaves candidate destruction on the
  // worker, never on the caller through a last-owner future race.
  template<typename T>
  class worker_handoff_t {
  public:
    bool publish(T value) {
      std::unique_lock lock(mutex);
      if (abandoned) return false;
      candidate.emplace(std::move(value));
      ready = true;
      changed.notify_all();
      changed.wait(lock, [&]() { return accepted || abandoned; });
      if (abandoned) {
        // Explicitly destroy on the producer before it can drop its shared state
        // reference; otherwise the caller may become the last handoff owner at
        // the timeout boundary and run the candidate destructor itself.
        candidate.reset();
        return false;
      }
      return accepted;
    }

    template<typename Clock, typename Duration, typename Cancelled>
    std::optional<T> accept_until(
      const std::chrono::time_point<Clock, Duration> &deadline,
      Cancelled &&cancelled,
      bool *was_cancelled = nullptr) {
      if (was_cancelled) *was_cancelled = false;
      std::unique_lock lock(mutex);
      while (!ready && !abandoned) {
        if (cancelled()) {
          if (was_cancelled) *was_cancelled = true;
          abandoned = true;
          changed.notify_all();
          return std::nullopt;
        }
        if (Clock::now() >= deadline) {
          abandoned = true;
          changed.notify_all();
          return std::nullopt;
        }
        const auto poll_interval = std::chrono::duration_cast<typename Clock::duration>(
          std::chrono::milliseconds(50));
        changed.wait_until(lock, std::min(deadline, Clock::now() + poll_interval));
      }
      if (!ready || abandoned) return std::nullopt;
      // A condition-variable wait can wake late (notably with coarse Windows
      // timers), or cancellation can race publication. Ready is not permission
      // to accept after the caller's budget/session has ended. The producer
      // still owns the candidate and must perform its destruction.
      const bool cancelled_after_publication = cancelled();
      if (cancelled_after_publication || Clock::now() >= deadline) {
        if (was_cancelled) *was_cancelled = cancelled_after_publication;
        abandoned = true;
        changed.notify_all();
        return std::nullopt;
      }
      auto result = std::move(candidate);
      candidate.reset();
      accepted = true;
      changed.notify_all();
      return result;
    }

  private:
    std::mutex mutex;
    std::condition_variable changed;
    std::optional<T> candidate;
    bool ready = false;
    bool accepted = false;
    bool abandoned = false;
  };

  struct encoder_selection_policy_t {
    bool include_experimental = false;
    bool fail_closed = false;
  };

  inline constexpr std::string_view canonical_encoder_name(
    std::string_view requested_encoder) noexcept {
    if (requested_encoder == "amdvce_legacy") {
      return "amdvce_ffmpeg";
    }
    if (requested_encoder == "amdvce") {
      return "amdvce_experimental";
    }
    return requested_encoder;
  }

  inline constexpr encoder_selection_policy_t encoder_selection_policy(
    std::string_view requested_encoder) noexcept {
    // Automatic selection prefers native AMF. Preserve explicit implementation
    // choices, including both historical aliases.
    const auto canonical_encoder = canonical_encoder_name(requested_encoder);
    return {
      requested_encoder.empty() || canonical_encoder == "amdvce_experimental",
      canonical_encoder == "amdvce_experimental" || canonical_encoder == "amdvce_ffmpeg",
    };
  }

  inline bool rate_control_requires_preanalysis(int mode) noexcept {
    // AMF uses these values consistently for AVC, HEVC, and AV1.
    return mode >= 4 && mode <= 6;  // QVBR, HQVBR, HQCBR
  }

  inline bool rate_control_supports_adaptive_quantization(const std::optional<int> &rate_control) noexcept {
    // All three AMF encoders use zero for CONSTANT_QP. AMD documents VBAQ/CAQ
    // as incompatible with CQP, so an enabled-by-default AQ setting must not turn
    // an otherwise valid CQP request into a driver-dependent configuration.
    return !rate_control || *rate_control != 0;
  }

  struct preanalysis_plan_t {
    bool enabled = false;
  };

  inline preanalysis_plan_t resolve_preanalysis(const std::optional<int> &rate_control,
                                                const std::optional<int> &explicit_preanalysis) noexcept {
    return {
      (rate_control && rate_control_requires_preanalysis(*rate_control)) ||
      (explicit_preanalysis && *explicit_preanalysis != 0)
    };
  }

  // Service only output that is already queued. Call at both sides of a capture
  // wait: the output pump may finish the previous frame while capture is waking.
  // In particular, never add a driver wait before converting the next image.
  template<class Session, class Deliver>
  bool deliver_ready_output(Session *session, Deliver &&deliver) {
    if (!session || !session->has_completed_output()) {
      return true;
    }
    auto ready = session->drain_frames(std::chrono::milliseconds::zero());
    if (ready.fatal || std::any_of(ready.frames.begin(), ready.frames.end(), [](const auto &frame) { return frame.fatal; })) {
      return false;
    }
    deliver(ready.frames);
    return true;
  }

  inline constexpr bool preanalysis_tail_flush_is_due(bool retained_tail_exists,
                                                       bool suppressed_until_fresh_conversion) noexcept {
    return retained_tail_exists && !suppressed_until_fresh_conversion;
  }

  // Executes potentially driver-blocking cleanup away from the caller. A timed
  // out worker deliberately retains ownership of its resources until it exits;
  // abandoning that session is safer than wedging the host process.
  template<typename Work, typename Rep, typename Period>
  bool run_with_timeout(Work &&work, std::chrono::duration<Rep, Period> timeout) {
    // std::thread's constructor throws std::system_error when the OS cannot
    // create a thread, and two callers run inside a `noexcept` fail-guard
    // destructor, where that would be an unconditional std::terminate. Keep the
    // work in shared state so a failed thread launch can still fall back to the
    // caller's own stack: the callable is moved into std::thread's shared state
    // before it can throw, so it cannot be reused directly.
    struct pending_work_t {
      std::decay_t<Work> work;
      std::promise<void> done;
    };

    auto pending = std::make_shared<pending_work_t>(
      pending_work_t {std::forward<Work>(work), std::promise<void>()}
    );
    auto done_future = pending->done.get_future();

    std::thread worker;
    try {
      worker = std::thread {
        [pending]() mutable {
          try {
            pending->work();
          } catch (...) {
            // Cleanup is best-effort; completion still releases the waiter.
          }
          try {
            pending->done.set_value();
          } catch (...) {
            // The waiter may already have abandoned the shared state.
          }
        }
      };
    } catch (...) {
      // Thread exhaustion is a transient host condition, not a wedged driver.
      // Running the cleanup here can block, but that is what every unbounded
      // teardown path already does, and it neither aborts the process nor
      // quarantines the AMD runtime for the rest of its lifetime.
      try {
        pending->work();
      } catch (...) {
      }
      return true;
    }

    if (done_future.wait_for(timeout) == std::future_status::ready) {
      worker.join();
      return true;
    }

    worker.detach();
    return false;
  }

}  // namespace amf::lifecycle
