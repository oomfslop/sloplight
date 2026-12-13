#include "../../../tests_common.h"

#include "src/platform/linux/hdr_policy.h"
#include "src/hdr_stream_policy.h"

namespace hdr = platf::linux_hdr;

TEST(LinuxHdrPolicy, SynthesizedHdrKeepsAnHdrStreamWithAnSdrCapture) {
  using video::hdr_stream_policy::requires_hdr_source;
  EXPECT_TRUE(requires_hdr_source(true, false));
  EXPECT_FALSE(requires_hdr_source(true, true));
  EXPECT_FALSE(requires_hdr_source(false, false));
  EXPECT_FALSE(requires_hdr_source(false, true));
}

TEST(LinuxHdrPolicy, PipeWireMetadataMatchesPrivateDisplayEdidLuminance) {
  const auto &metadata = hdr::pipewire_mastering_metadata(true);
  EXPECT_EQ(metadata.max_display_luminance, 1000);
  EXPECT_EQ(metadata.max_full_frame_luminance, 590);
  EXPECT_EQ(metadata.min_display_luminance, 1);
  EXPECT_EQ(metadata.max_content_light_level, 0);
  EXPECT_EQ(metadata.max_frame_average_light_level, 0);
}

TEST(LinuxHdrPolicy, PhysicalPipeWireSourceKeepsGenericMetadata) {
  const auto &metadata = hdr::pipewire_mastering_metadata(false);
  EXPECT_EQ(metadata.max_display_luminance, 4000);
  EXPECT_EQ(metadata.max_full_frame_luminance, 0);
  EXPECT_EQ(metadata.min_display_luminance, 1);
}

TEST(LinuxHdrPolicy, KmsHdrAcceptsOnlyPqEotf) {
  EXPECT_FALSE(hdr::is_hdr10_eotf(0));
  EXPECT_FALSE(hdr::is_hdr10_eotf(1));
  EXPECT_TRUE(hdr::is_hdr10_eotf(2));
  EXPECT_FALSE(hdr::is_hdr10_eotf(3));
}
