/**
 * @file tests/unit/platform/windows/test_native_amf_review.cpp
 * @brief Behavioral tests for native AMF ownership and lifecycle policy.
 */

#include "src/amf/amf_lifecycle.h"

#include <array>
#include <cstdio>
#include <atomic>
#include <chrono>
#include <memory>
#include <thread>
#include <vector>

#ifndef SUNSHINE_AMF_LIFECYCLE_STANDALONE
  #include "../../../tests_common.h"
#endif

using namespace std::chrono_literals;

namespace {

  struct ready_output_session_t {
    struct frame_t {
      int index;
      bool fatal = false;
    };
    struct result_t {
      std::vector<frame_t> frames;
      bool fatal = false;
    } queued;
    int drains = 0;
    std::chrono::milliseconds timeout {99};

    bool has_completed_output() const {
      return !queued.frames.empty();
    }
    result_t drain_frames(std::chrono::milliseconds wait) {
      ++drains;
      timeout = wait;
      return std::exchange(queued, {});
    }
  };

  bool capture_wait_completion_is_delivered_before_conversion() {
    ready_output_session_t session;
    std::vector<int> events;
    auto deliver = [&](auto &frames) {
      for (auto &frame : frames) events.push_back(frame.index);
    };
    if (!amf::lifecycle::deliver_ready_output(&session, deliver) || session.drains != 0) return false;
    // Output arrives during capture's wait; a catch-up batch must retain order.
    session.queued.frames = {{41}, {42}};
    if (!amf::lifecycle::deliver_ready_output(&session, deliver)) return false;
    events.push_back(43);  // Convert the newly captured image only after delivery.
    if (!amf::lifecycle::deliver_ready_output(&session, deliver)) return false;
    return events == std::vector<int> {41, 42, 43} && session.drains == 1 && session.timeout == 0ms;
  }

  bool ready_output_drain_is_optional_and_propagates_failures() {
    bool delivered = false;
    auto deliver = [&](auto &) { delivered = true; };
    if (!amf::lifecycle::deliver_ready_output<ready_output_session_t>(nullptr, deliver)) return false;
    for (bool batch_fatal : {false, true}) {
      ready_output_session_t session;
      session.queued = {{{41, !batch_fatal}}, batch_fatal};
      if (amf::lifecycle::deliver_ready_output(&session, deliver) || delivered ||
          session.drains != 1 || session.timeout != 0ms) return false;
    }
    return !delivered;
  }

  enum class fake_amf_result_e {
    ok,
    input_full,
    failed
  };

  bool automatic_prefers_native_and_explicit_choices_are_strict() {
    const auto automatic = amf::lifecycle::encoder_selection_policy("");
    const auto stable = amf::lifecycle::encoder_selection_policy("amdvce_ffmpeg");
    const auto experimental = amf::lifecycle::encoder_selection_policy("amdvce_experimental");
    const auto stable_alias = amf::lifecycle::encoder_selection_policy("amdvce_legacy");
    const auto experimental_alias = amf::lifecycle::encoder_selection_policy("amdvce");

    return automatic.include_experimental && !automatic.fail_closed &&
           !stable.include_experimental && stable.fail_closed &&
           experimental.include_experimental && experimental.fail_closed &&
           !stable_alias.include_experimental && stable_alias.fail_closed &&
           experimental_alias.include_experimental && experimental_alias.fail_closed;
  }

  bool initialization_fallback_respects_success_and_explicit_choices() {
    using namespace amf::lifecycle;
    using result_t = initialization_result_t<std::unique_ptr<int>>;
    int native_calls = 0, legacy_calls = 0, logs = 0;
    initialization_fallback_t automatic;
    auto success = [&]() -> result_t { ++native_calls; return {std::make_unique<int>(42), initialization_failure_e::none}; };
    auto legacy = [&]() -> result_t { ++legacy_calls; return {std::make_unique<int>(17), initialization_failure_e::none}; };
    auto log = [&](auto) { ++logs; };
    auto result = automatic.initialize(true, true, success, legacy, log);
    if (!result.value || **result.value != 42 || automatic.legacy || native_calls != 1 || legacy_calls || logs) return false;
    initialization_fallback_t explicit_native;
    auto failure = []() -> result_t { return {std::nullopt, initialization_failure_e::encoder_init}; };
    if (explicit_native.initialize(false, true, failure, legacy, log).value || explicit_native.legacy || legacy_calls || logs) return false;
    initialization_fallback_t explicit_legacy {.legacy = true};
    result = explicit_legacy.initialize(false, true, success, legacy, log);
    return result.value && **result.value == 17 && native_calls == 1 && legacy_calls == 1 && logs == 0;
  }

  bool successful_rollback_uses_the_same_stream_format() {
    using namespace amf::lifecycle;
    using format_t = std::array<int, 4>; // codec, depth, chroma, HDR
    using result_t = initialization_result_t<format_t>;
    const format_t requested {2, 10, 0, 1};
    initialization_fallback_t stream;
    int native_calls = 0, legacy_calls = 0, logs = 0;
    auto native = [&]() -> result_t { ++native_calls; return {std::nullopt, initialization_failure_e::encoder_init}; };
    auto legacy = [&]() -> result_t { ++legacy_calls; return {requested, initialization_failure_e::none}; };
    auto result = stream.initialize(true, true, native, legacy, [&](auto) { ++logs; });
    if (!result.value || *result.value != requested || !stream.legacy || native_calls != 1 || legacy_calls != 1 || logs != 1) return false;
    result = stream.initialize(true, true, native, legacy, [&](auto) { ++logs; });
    return result.value && *result.value == requested && native_calls == 1 && legacy_calls == 2 && logs == 1;
  }

  bool encoder_initialization_fallback_is_bounded_and_owned() {
    using namespace amf::lifecycle;
    struct owned_t {
      int &live;
      explicit owned_t(int &count): live(count) { ++live; }
      ~owned_t() { --live; }
    };
    using result_t = initialization_result_t<std::unique_ptr<owned_t>>;
    for (auto failure : {initialization_failure_e::encoder_create, initialization_failure_e::encoder_init}) {
      int live = 0, native_calls = 0, legacy_calls = 0, logs = 0;
      initialization_fallback_t stream;
      auto native = [&]() -> result_t {
        ++native_calls;
        auto partial = std::make_unique<owned_t>(live);
        return {std::nullopt, failure};
      };
      auto failed_legacy = [&]() -> result_t {
        ++legacy_calls;
        if (live != 0) return {std::make_unique<owned_t>(live), initialization_failure_e::none};
        auto partial = std::make_unique<owned_t>(live);
        return {std::nullopt, initialization_failure_e::encoder_init};
      };
      auto log = [&](auto reason) { if (live == 0 && reason == failure) ++logs; };
      auto result = stream.initialize(true, true, native, failed_legacy, log);
      if (result.value || live || !stream.legacy || native_calls != 1 || legacy_calls != 1 || logs != 1) return false;
      // A failed rollback is terminal: neither implementation is tried again.
      result = stream.initialize(true, true, native, failed_legacy, log);
      if (result.value || live || native_calls != 1 || legacy_calls != 1 || logs != 1) return false;
      initialization_fallback_t next_stream;
      auto success = [&]() -> result_t { ++native_calls; return {std::make_unique<owned_t>(live), initialization_failure_e::none}; };
      result = next_stream.initialize(true, true, success, failed_legacy, log);
      if (!result.value || next_stream.legacy || native_calls != 2 || legacy_calls != 1 || live != 1) return false;
      result.value.reset();
      if (live) return false;
    }
    return true;
  }

  bool unrelated_or_unsupported_failures_never_fallback() {
    using namespace amf::lifecycle;
    using result_t = initialization_result_t<int>;
    for (auto failure : {initialization_failure_e::unsupported_format, initialization_failure_e::device_or_capture,
                         initialization_failure_e::conversion, initialization_failure_e::network,
                         initialization_failure_e::cancelled, initialization_failure_e::busy,
                         initialization_failure_e::unsafe_runtime}) {
      initialization_fallback_t stream;
      int rollbacks = 0;
      auto result = stream.initialize(true, true,
        [&]() -> result_t { return {std::nullopt, failure}; },
        [&]() -> result_t { ++rollbacks; return {17, initialization_failure_e::none}; }, [](auto) {});
      if (result.value || result.failure != failure || rollbacks || stream.legacy) return false;
    }
    initialization_fallback_t incompatible;
    auto result = incompatible.initialize(true, false,
      []() -> result_t { return {std::nullopt, initialization_failure_e::encoder_init}; },
      []() -> result_t { return {17, initialization_failure_e::none}; }, [](auto) {});
    return !result.value && !incompatible.legacy;
  }

  bool rollback_preserves_negotiated_format_requirements() {
    using amf::lifecycle::legacy_stream_format_compatible;
    return legacy_stream_format_compatible(0, 0, false, false, false) &&
           legacy_stream_format_compatible(1, 0, true, false, false) &&
           legacy_stream_format_compatible(2, 0, true, false, false) &&
           !legacy_stream_format_compatible(0, 0, true, false, false) &&
           !legacy_stream_format_compatible(1, 1, false, false, false) &&
           !legacy_stream_format_compatible(3, 0, false, false, false) &&
           !legacy_stream_format_compatible(1, 0, false, true, false) &&
           !legacy_stream_format_compatible(2, 0, false, false, true) &&
           legacy_stream_format_compatible(1, 0, true, false, false, 1, true) &&
           !legacy_stream_format_compatible(1, 0, true, false, false, 1, false);
  }

  bool teardown_timeout_returns_control_before_a_wedged_destructor() {
    struct slow_resource_t {
      std::atomic<bool> *destroyed;
      std::atomic<bool> *release;
      ~slow_resource_t() {
        // Keep destruction blocked until the watchdog returns, independent of
        // thread-launch cost or Windows timer granularity.
        release->wait(false, std::memory_order_acquire);
        destroyed->store(true, std::memory_order_release);
      }
    };

    std::atomic<bool> destroyed {false};
    std::atomic<bool> release {false};
    auto resource = std::make_unique<slow_resource_t>();
    resource->destroyed = &destroyed;
    resource->release = &release;
    const auto start = std::chrono::steady_clock::now();
    const bool completed = amf::lifecycle::run_with_timeout(
      [resource = std::move(resource)]() mutable { resource.reset(); },
      5ms);
    const auto elapsed = std::chrono::steady_clock::now() - start;
    const bool returned_before_destruction = !destroyed.load(std::memory_order_acquire);
    release.store(true, std::memory_order_release);
    release.notify_one();

    const auto cleanup_deadline = std::chrono::steady_clock::now() + 1s;
    while (!destroyed.load(std::memory_order_acquire) && std::chrono::steady_clock::now() < cleanup_deadline) {
      std::this_thread::sleep_for(1ms);
    }
    // Generous bound: the point is "returned promptly instead of blocking on the
    // wedged destructor", not a scheduler-sensitive exact latency.
    return !completed && returned_before_destruction && elapsed < 2s && destroyed.load(std::memory_order_acquire);
  }

  bool runtime_gate_fences_initialization_against_teardown_and_quarantine() {
    amf::lifecycle::native_runtime_gate_t gate;
    if (!gate.try_begin_initialization()) {
      return false;
    }
    std::atomic<bool> teardown_entered {false};
    std::thread teardown {[&]() {
      if (gate.begin_teardown()) {
        teardown_entered.store(true, std::memory_order_release);
        gate.finish_teardown(true);
      }
    }};
    std::this_thread::sleep_for(5ms);
    if (teardown_entered.load(std::memory_order_acquire) || gate.runtime_is_idle()) {
      gate.cancel_initialization();
      teardown.join();
      return false;
    }
    gate.cancel_initialization();
    teardown.join();
    if (!gate.runtime_is_idle() || !gate.try_begin_initialization()) {
      return false;
    }
    gate.quarantine_initialization();
    return !gate.finish_initialization() && gate.is_quarantined() &&
           !gate.runtime_is_idle() && !gate.try_begin_initialization();
  }

  bool timed_out_teardown_quarantines_and_retains_the_runtime_fence() {
    amf::lifecycle::native_runtime_gate_t gate;
    if (!gate.begin_teardown()) return false;
    gate.finish_teardown(false);
    const auto start = std::chrono::steady_clock::now();
    const bool second_teardown_entered = gate.begin_teardown();
    return !second_teardown_entered &&
           std::chrono::steady_clock::now() - start < 50ms &&
           gate.is_quarantined() && gate.operation_in_progress() &&
           !gate.try_begin_initialization() && !gate.runtime_is_idle();
  }

  bool timed_out_worker_handoff_reaps_on_the_producer_thread() {
    struct resource_t {
      std::thread::id *destroyed_on;
      ~resource_t() { *destroyed_on = std::this_thread::get_id(); }
    };

    auto handoff = std::make_shared<amf::lifecycle::worker_handoff_t<std::unique_ptr<resource_t>>>();
    std::thread::id destroyed_on;
    std::thread::id worker_id;
    std::atomic<bool> publish_after_timeout {false};
    std::thread worker {[&]() {
      worker_id = std::this_thread::get_id();
      publish_after_timeout.wait(false, std::memory_order_acquire);
      auto resource = std::make_unique<resource_t>();
      resource->destroyed_on = &destroyed_on;
      handoff->publish(std::move(resource));
    }};
    const auto accepted = handoff->accept_until(
      std::chrono::steady_clock::now() + 2ms,
      []() { return false; });
    // A slow thread constructor must not make the producer's result ready
    // before the test establishes its deadline.
    publish_after_timeout.store(true, std::memory_order_release);
    publish_after_timeout.notify_one();
    worker.join();
    return !accepted && destroyed_on == worker_id;
  }

  bool ready_handoff_rechecks_deadline_and_cancellation() {
    struct resource_t {
      std::thread::id &destroyed_on;
      ~resource_t() { destroyed_on = std::this_thread::get_id(); }
    };
    struct candidate_t {
      std::unique_ptr<resource_t> resource;
      std::atomic<bool> &stored;
      candidate_t(std::unique_ptr<resource_t> owned, std::atomic<bool> &ready): resource(std::move(owned)), stored(ready) {}
      candidate_t(candidate_t &&other) noexcept: resource(std::move(other.resource)), stored(other.stored) {
        stored.store(true, std::memory_order_release);
        stored.notify_one();
      }
    };
    for (bool cancelled : {false, true}) {
      std::atomic<bool> stored {false};
      std::thread::id destroyed_on, producer_id;
      auto handoff = std::make_shared<amf::lifecycle::worker_handoff_t<candidate_t>>();
      std::thread producer {[&]() {
        producer_id = std::this_thread::get_id();
        handoff->publish(candidate_t {std::make_unique<resource_t>(destroyed_on), stored});
      }};
      // The candidate move runs under the handoff mutex. Once we acquire that
      // mutex, publish has set ready and parked the producer: no timing sleeps.
      stored.wait(false, std::memory_order_acquire);
      bool was_cancelled = false;
      auto accepted = handoff->accept_until(
        std::chrono::steady_clock::now() + (cancelled ? 1s : -1s),
        [&]() { return cancelled; }, &was_cancelled);
      producer.join();
      if (accepted || was_cancelled != cancelled || destroyed_on != producer_id) return false;
    }
    return true;
  }

  bool normal_cancellation_does_not_quarantine_the_runtime() {
    amf::lifecycle::native_runtime_gate_t gate;
    if (!gate.try_begin_initialization()) return false;
    auto handoff = std::make_shared<amf::lifecycle::worker_handoff_t<int>>();
    bool was_cancelled = false;
    const auto accepted = handoff->accept_until(
      std::chrono::steady_clock::now() + 1s,
      []() { return true; },
      &was_cancelled);
    gate.cancel_initialization();
    return !accepted && was_cancelled && !gate.is_quarantined() &&
           gate.runtime_is_idle();
  }

  bool teardown_gate_contention_respects_its_deadline() {
    amf::lifecycle::native_runtime_gate_t gate;
    if (!gate.try_begin_initialization()) return false;
    const auto start = std::chrono::steady_clock::now();
    const auto admission = gate.begin_teardown_until(start + 2ms);
    const auto elapsed = std::chrono::steady_clock::now() - start;
    gate.cancel_initialization();
    return admission == amf::lifecycle::teardown_admission_e::contended &&
           elapsed < 2s && !gate.is_quarantined() &&
           gate.runtime_is_idle();
  }

}  // namespace

#ifdef SUNSHINE_AMF_LIFECYCLE_STANDALONE

int main() {
  const std::pair<const char *, bool (*)()> cases[] {
    {"capture_wait_completion_is_delivered_before_conversion", capture_wait_completion_is_delivered_before_conversion},
    {"ready_output_drain_is_optional_and_propagates_failures", ready_output_drain_is_optional_and_propagates_failures},
    {"automatic_prefers_native_and_explicit_choices_are_strict", automatic_prefers_native_and_explicit_choices_are_strict},
    {"initialization_fallback_respects_success_and_explicit_choices", initialization_fallback_respects_success_and_explicit_choices},
    {"successful_rollback_uses_the_same_stream_format", successful_rollback_uses_the_same_stream_format},
    {"encoder_initialization_fallback_is_bounded_and_owned", encoder_initialization_fallback_is_bounded_and_owned},
    {"unrelated_or_unsupported_failures_never_fallback", unrelated_or_unsupported_failures_never_fallback},
    {"rollback_preserves_negotiated_format_requirements", rollback_preserves_negotiated_format_requirements},
    {"teardown_timeout_returns_control_before_a_wedged_destructor", teardown_timeout_returns_control_before_a_wedged_destructor},
    {"runtime_gate_fences_initialization_against_teardown_and_quarantine", runtime_gate_fences_initialization_against_teardown_and_quarantine},
    {"timed_out_teardown_quarantines_and_retains_the_runtime_fence", timed_out_teardown_quarantines_and_retains_the_runtime_fence},
    {"timed_out_worker_handoff_reaps_on_the_producer_thread", timed_out_worker_handoff_reaps_on_the_producer_thread},
    {"ready_handoff_rechecks_deadline_and_cancellation", ready_handoff_rechecks_deadline_and_cancellation},
    {"normal_cancellation_does_not_quarantine_the_runtime", normal_cancellation_does_not_quarantine_the_runtime},
    {"teardown_gate_contention_respects_its_deadline", teardown_gate_contention_respects_its_deadline},
  };
  int failed = 0;
  for (const auto &[name, run] : cases) {
    if (!run()) {
      std::fprintf(stderr, "FAILED: %s\n", name);
      ++failed;
    }
  }
  std::fprintf(stdout, "%zu native AMF policy cases, %d failures\n", std::size(cases), failed);
  return failed ? 1 : 0;
}

#else

TEST(SunshineNativeAmfReview, CaptureWaitCompletionIsDeliveredBeforeConversion) {
  EXPECT_TRUE(capture_wait_completion_is_delivered_before_conversion());
}

TEST(SunshineNativeAmfReview, ReadyOutputDrainIsOptionalAndPropagatesFailures) {
  EXPECT_TRUE(ready_output_drain_is_optional_and_propagates_failures());
}

TEST(SunshineNativeAmfReview, InitializationFallbackRespectsSuccessAndExplicitChoices) {
  EXPECT_TRUE(initialization_fallback_respects_success_and_explicit_choices());
}
TEST(SunshineNativeAmfReview, SuccessfulRollbackUsesTheSameStreamFormat) {
  EXPECT_TRUE(successful_rollback_uses_the_same_stream_format());
}
TEST(SunshineNativeAmfReview, EncoderInitializationFallbackIsBoundedAndOwned) {
  EXPECT_TRUE(encoder_initialization_fallback_is_bounded_and_owned());
}
TEST(SunshineNativeAmfReview, UnrelatedOrUnsupportedFailuresNeverFallback) {
  EXPECT_TRUE(unrelated_or_unsupported_failures_never_fallback());
}
TEST(SunshineNativeAmfReview, RollbackPreservesNegotiatedFormatRequirements) {
  EXPECT_TRUE(rollback_preserves_negotiated_format_requirements());
}

TEST(SunshineNativeAmfReview, AutomaticPrefersNativeAndExplicitChoicesAreStrict) {
  EXPECT_TRUE(automatic_prefers_native_and_explicit_choices_are_strict());
}

TEST(SunshineNativeAmfReview, TeardownTimeoutReturnsControl) {
  EXPECT_TRUE(teardown_timeout_returns_control_before_a_wedged_destructor());
}

TEST(SunshineNativeAmfReview, RuntimeGateFencesInitializationAgainstTeardownAndQuarantine) {
  EXPECT_TRUE(runtime_gate_fences_initialization_against_teardown_and_quarantine());
}

TEST(SunshineNativeAmfReview, TimedOutTeardownQuarantinesAndRetainsRuntimeFence) {
  EXPECT_TRUE(timed_out_teardown_quarantines_and_retains_the_runtime_fence());
}

TEST(SunshineNativeAmfReview, TimedOutWorkerHandoffReapsOnProducerThread) {
  EXPECT_TRUE(timed_out_worker_handoff_reaps_on_the_producer_thread());
}

TEST(SunshineNativeAmfReview, ReadyHandoffRechecksDeadlineAndCancellation) {
  EXPECT_TRUE(ready_handoff_rechecks_deadline_and_cancellation());
}

TEST(SunshineNativeAmfReview, NormalCancellationDoesNotQuarantineRuntime) {
  EXPECT_TRUE(normal_cancellation_does_not_quarantine_the_runtime());
}

TEST(SunshineNativeAmfReview, TeardownGateContentionRespectsDeadline) {
  EXPECT_TRUE(teardown_gate_contention_respects_its_deadline());
}

#endif
