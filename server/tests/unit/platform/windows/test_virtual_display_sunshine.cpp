/**
 * @file tests/unit/platform/windows/test_virtual_display_sunshine.cpp
 * @brief Pure virtual-display identity, session, and capture policy tests.
 */
#include <gtest/gtest.h>

#ifdef _WIN32
  #include <src/platform/windows/virtual_display.h>
  #include <src/platform/windows/wgc_capture_policy.h>

  #include <cstring>

TEST(SunshineVirtualDisplay, RecommendedScaleTracksTheShortResolutionEdge) {
  EXPECT_EQ(VDISPLAY::effective_virtual_display_scale_percent(-1, 1920, 1080), 125u);
  EXPECT_EQ(VDISPLAY::effective_virtual_display_scale_percent(-1, 2560, 1440), 175u);
  EXPECT_EQ(VDISPLAY::effective_virtual_display_scale_percent(-1, 3840, 2160), 250u);
  EXPECT_EQ(VDISPLAY::effective_virtual_display_scale_percent(-1, 3440, 1440), 175u);
  EXPECT_EQ(VDISPLAY::effective_virtual_display_scale_percent(-1, 1440, 2560), 175u);
}

TEST(SunshineVirtualDisplay, ConfiguredScalePreservesAutomaticAndExactValues) {
  EXPECT_EQ(VDISPLAY::effective_virtual_display_scale_percent(0, 3840, 2160), 0u);
  EXPECT_EQ(VDISPLAY::effective_virtual_display_scale_percent(200, 1920, 1080), 200u);
}

TEST(SunshineVirtualDisplay, StableVirtualDisplayUuidKeepsCanonicalUuidBytes) {
  const std::string client_uuid = "1d6f6f2a-4f29-41b2-958f-6f01d7583f4b";
  EXPECT_EQ(VDISPLAY::virtualDisplayUuidFromStableId(client_uuid), uuid_util::uuid_t::parse(client_uuid));
}

TEST(SunshineVirtualDisplay, RecoveryJournalRawUuidRoundTripsDriverGuidBytes) {
  constexpr std::string_view raw_guid = "EAADBAA7-AFE9-2232-FF17-F29CD76380DD";
  const auto parsed = uuid_util::uuid_t::parse_raw(std::string {raw_guid});
  EXPECT_EQ(parsed.string(), raw_guid);
  EXPECT_FALSE(parsed == uuid_util::uuid_t::parse(std::string {raw_guid}));
}

TEST(SunshineVirtualDisplay, RecoveryJournalRawUuidRejectsMalformedString) {
  EXPECT_THROW(
    uuid_util::uuid_t::parse_raw("EAADBAA7-AFE9-2232-FF17-F29CD76380DG"),
    std::invalid_argument
  );
}

TEST(SunshineVirtualDisplay, StableVirtualDisplayUuidDerivesNonCanonicalClientId) {
  const auto first = VDISPLAY::virtualDisplayUuidFromStableId("0123456789ABCDEF");
  EXPECT_EQ(first, VDISPLAY::virtualDisplayUuidFromStableId("0123456789ABCDEF"));
  EXPECT_NE(first, VDISPLAY::virtualDisplayUuidFromStableId("FEDCBA9876543210"));
}

TEST(SunshineVirtualDisplay, PersistentIdentityUsesTheReservedEnsureStableId) {
  const auto persistent = VDISPLAY::persistentVirtualDisplayUuid();
  EXPECT_EQ(
    persistent,
    VDISPLAY::virtualDisplayUuidFromStableId(std::string {VDISPLAY::policy::ensure_display_stable_id})
  );
  EXPECT_NE(persistent, VDISPLAY::virtualDisplayUuidFromStableId("C19912B3-2432-D020-368E-65EC0EDD3C72"));
}

TEST(SunshineVirtualDisplay, SharedPersistentGuidUsesTheReservedUuidBytes) {
  const auto persistent = VDISPLAY::persistentVirtualDisplayUuid();
  GUID expected {};
  std::memcpy(&expected, persistent.b8, sizeof(expected));

  const auto shared = VDISPLAY::sharedVirtualDisplayGuid();
  const auto repeated = VDISPLAY::sharedVirtualDisplayGuid();
  EXPECT_EQ(0, std::memcmp(&shared, &expected, sizeof(shared)));
  EXPECT_EQ(0, std::memcmp(&shared, &repeated, sizeof(shared)));
}

TEST(SunshineVirtualDisplay, EnsureDisplayReservedIdentityNeverCollidesWithClients) {
  const auto reserved = VDISPLAY::virtualDisplayUuidFromStableId(
    std::string {VDISPLAY::policy::ensure_display_stable_id}
  );
  EXPECT_EQ(
    reserved,
    VDISPLAY::virtualDisplayUuidFromStableId(std::string {VDISPLAY::policy::ensure_display_stable_id})
  );
  EXPECT_NE(reserved, VDISPLAY::virtualDisplayUuidFromStableId("C19912B3-2432-D020-368E-65EC0EDD3C72"));
  EXPECT_NE(reserved, VDISPLAY::virtualDisplayUuidFromStableId("2430544F-24C6-860F-B981-B84D70E57BFF"));
}

TEST(SunshineVirtualDisplay, EncoderProbeEnsureDisplaySkippedForPerClientVirtualDisplay) {
  EXPECT_TRUE(VDISPLAY::policy::should_ensure_probe_display(false));
  EXPECT_FALSE(VDISPLAY::policy::should_ensure_probe_display(true));
}

TEST(SunshineVirtualDisplay, ResumeRequiresExactVirtualDisplayMatch) {
  EXPECT_FALSE(VDISPLAY::policy::allow_generic_resume_fallback());
}

TEST(SunshineVirtualDisplay, ActiveRtspJoinSkipsVirtualDisplayPreparation) {
  EXPECT_FALSE(VDISPLAY::policy::should_prepare_display_for_new_session(false));
  EXPECT_TRUE(VDISPLAY::policy::should_prepare_display_for_new_session(true));
}

TEST(SunshineVirtualDisplay, AcceptsVirtualDisplaySentinel) {
  EXPECT_TRUE(VDISPLAY::policy::is_virtual_display_selection("sunshine:virtual_display", false));
  EXPECT_TRUE(VDISPLAY::policy::is_virtual_display_selection("SUNSHINE:VIRTUAL_DISPLAY", false));
  EXPECT_FALSE(VDISPLAY::policy::is_virtual_display_selection("sunshine:sudovda_virtual_display", false));
  EXPECT_TRUE(VDISPLAY::policy::is_virtual_display_selection("sunshine:sudovda_virtual_display", true));
  EXPECT_FALSE(VDISPLAY::policy::is_virtual_display_selection("DISPLAY1", true));
}

TEST(SunshineWgcCapture, UsesFp16ForAdvancedColorTargets) {
  using namespace platf::dxgi::wgc_policy;
  EXPECT_EQ(select_capture_surface_format(true, false, true, false), capture_surface_format::rgba16_float);
  EXPECT_EQ(select_capture_surface_format(true, false, false, true), capture_surface_format::rgba16_float);
  EXPECT_EQ(select_capture_surface_format(true, true, true, true), capture_surface_format::bgra8);
  EXPECT_EQ(select_capture_surface_format(false, false, true, true), capture_surface_format::bgra8);
}

TEST(SunshineWgcCapture, HelperStartupAndStopAreBounded) {
  EXPECT_EQ(platf::dxgi::wgc_policy::helper_stop_timeout_ms, 3000u);
}

TEST(SunshineWgcCapture, FramePoolStartsLowLatencyAndCanAdapt) {
  using namespace platf::dxgi::wgc_policy;
  EXPECT_EQ(low_latency_initial_buffer_size, 1u);
  EXPECT_EQ(maximum_buffer_size(false), 2u);
  EXPECT_EQ(maximum_buffer_size(true), 1u);
  EXPECT_TRUE(buffer_pool_is_quiet(true, false, false, 1, 2));
  EXPECT_TRUE(buffer_pool_is_quiet(true, false, false, 0, 1));
  EXPECT_FALSE(buffer_pool_is_quiet(true, false, true, 1, 2));
  EXPECT_FALSE(buffer_pool_is_quiet(true, true, false, 1, 2));
}

#endif
