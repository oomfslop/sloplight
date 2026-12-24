/**
 * @file tests/unit/test_nvenc_config.cpp
 * @brief Test the NVENC backend selection.
 */
#include <gtest/gtest.h>

#include "src/nvenc/nvenc_config.h"

TEST(NvencConfigTest, NativeLinuxBackendIsDefaultAndExplicitSelectionFailsClosed) {
  const auto automatic = nvenc::encoder_selection_policy("");
  const auto native = nvenc::encoder_selection_policy("nvenc");
  const auto native_alias = nvenc::encoder_selection_policy("nvenc_experimental");
  const auto legacy = nvenc::encoder_selection_policy("nvenc_legacy");

  EXPECT_TRUE(automatic.include_native);
  EXPECT_FALSE(automatic.fail_closed);
  EXPECT_TRUE(native.include_native);
  EXPECT_TRUE(native.fail_closed);
  EXPECT_TRUE(native_alias.include_native);
  EXPECT_TRUE(native_alias.fail_closed);
  EXPECT_FALSE(legacy.include_native);
  EXPECT_FALSE(legacy.fail_closed);
  EXPECT_EQ(nvenc::canonical_encoder_name("nvenc_experimental"), "nvenc");
}
