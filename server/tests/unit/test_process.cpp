/**
 * @file tests/unit/test_process.cpp
 * @brief Application display policy tests.
 */
#include "../tests_common.h"

#include <src/app_display_policy.h>

#include <algorithm>
#include <filesystem>
#include <map>

namespace {
  using proc::display_policy::app_override_e;

  TEST(ProcessDisplayPolicy, GlobalVirtualModeIsInheritedWithoutAppOverride) {
    EXPECT_TRUE(proc::display_policy::resolve_virtual_display_request(true, app_override_e::inherit));
  }

  TEST(ProcessDisplayPolicy, ExplicitPhysicalAppOverrideWinsOverGlobalVirtualMode) {
    EXPECT_FALSE(proc::display_policy::resolve_virtual_display_request(true, app_override_e::physical));
  }

  TEST(ProcessDisplayPolicy, ExplicitVirtualAppOverrideWinsOverGlobalPhysicalMode) {
    EXPECT_TRUE(proc::display_policy::resolve_virtual_display_request(false, app_override_e::virtual_display));
  }
}  // namespace
