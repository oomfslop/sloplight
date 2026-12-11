/**
 * @file tests/unit/test_lossless_scaling.cpp
 */
#include "../tests_common.h"

#include <src/platform/windows/lossless_scaling_policy.h>

namespace {

  using platf::lossless::policy::restart_state;

  TEST(LosslessScalingRuntime, EnablesScalingWithoutFrameGeneration) {
    EXPECT_TRUE(platf::lossless::policy::should_enable_runtime(true, false));
  }

  TEST(LosslessScalingRuntime, PreservesLegacyFrameGenerationActivation) {
    EXPECT_TRUE(platf::lossless::policy::should_enable_runtime(false, true));
  }

  TEST(LosslessScalingRuntime, StaysDisabledWithoutEitherFeature) {
    EXPECT_FALSE(platf::lossless::policy::should_enable_runtime(false, false));
  }

  TEST(LosslessScalingRestart, LaunchesWhenNoHelperRunning) {
    restart_state state;
    state.stopped = false;
    EXPECT_TRUE(platf::lossless::policy::should_launch_new_instance(state, false));
  }

  TEST(LosslessScalingRestart, SkipsWhenExistingHelperRunning) {
    restart_state state {.running_process_count = 1};
    state.stopped = false;
    EXPECT_FALSE(platf::lossless::policy::should_launch_new_instance(state, false));
  }

  TEST(LosslessScalingRestart, LaunchesAfterStop) {
    restart_state state {.running_process_count = 1};
    state.stopped = true;
    EXPECT_TRUE(platf::lossless::policy::should_launch_new_instance(state, false));
  }

  TEST(LosslessScalingRestart, ForceLaunchOverridesState) {
    restart_state state {.running_process_count = 1};
    state.stopped = false;
    EXPECT_TRUE(platf::lossless::policy::should_launch_new_instance(state, true));
  }

  TEST(LosslessScalingFocusCandidate, FilteredCandidateRequiresWindow) {
    EXPECT_FALSE(platf::lossless::policy::should_accept_focus_candidate(true, true, false));
  }

  TEST(LosslessScalingFocusCandidate, FilteredCandidateAcceptsMatchingWindowedProcess) {
    EXPECT_TRUE(platf::lossless::policy::should_accept_focus_candidate(true, true, true));
  }

  TEST(LosslessScalingFocusCandidate, FilteredCandidateRejectsPathMismatch) {
    EXPECT_FALSE(platf::lossless::policy::should_accept_focus_candidate(true, false, true));
  }

  TEST(LosslessScalingFocusCandidate, UnfilteredCandidateStillRequiresWindow) {
    EXPECT_FALSE(platf::lossless::policy::should_accept_focus_candidate(false, false, false));
    EXPECT_TRUE(platf::lossless::policy::should_accept_focus_candidate(false, false, true));
  }

  TEST(LosslessScalingFilter, NormalizesAndJoinsExecutableNames) {
    EXPECT_EQ(
      platf::lossless::policy::build_executable_filter({L"Re9.exe", L"helper.EXE"}),
      L"re9.exe;helper.exe"
    );
  }

  TEST(LosslessScalingLaunchExe, GameTargetDoesNotOverrideLosslessScalingPath) {
    auto selected = platf::lossless::policy::select_launch_executable({
      .lossless_scaling = L"custom-lossless.exe",
      .game = L"game.exe",
    });
    ASSERT_TRUE(selected.has_value());
    EXPECT_EQ(*selected, L"custom-lossless.exe");
  }

  TEST(LosslessScalingLaunchExe, MissingLosslessScalingPathDoesNotLaunchGame) {
    auto selected = platf::lossless::policy::select_launch_executable({
      .lossless_scaling = std::nullopt,
      .game = L"game.exe",
    });
    EXPECT_FALSE(selected.has_value());
  }

}  // namespace
