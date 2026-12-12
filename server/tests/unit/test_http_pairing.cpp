/**
 * @file tests/unit/test_http_pairing.cpp
 * @brief Test the data-only HTTP pairing policy used by src/nvhttp.cpp.
 */

#include "../tests_common.h"

#include <src/http_pairing_policy.h>

namespace pairing_policy = nvhttp::pairing_policy;

TEST(HttpPairingClientNames, DisplayClientNameSkipsSelfPlaceholder) {
  ASSERT_EQ(pairing_policy::display_client_name("Living Room", "TTV", "Vibeshine"), "Living Room");
  ASSERT_EQ(pairing_policy::display_client_name(" self ", "TTV", "Vibeshine"), "TTV");
  ASSERT_EQ(pairing_policy::display_client_name("", " self ", "Vibeshine"), "Vibeshine");
  ASSERT_EQ(pairing_policy::display_client_name("self", "", ""), "Sunshine");
}

TEST(HttpPairingAdmission, BoundsPendingState) {
  constexpr std::string_view unique_id = "ABCDEF01-2345-6789-ABCD-EF0123456789";
  constexpr std::string_view certificate = "AABB";
  constexpr std::string_view salt = "00112233445566778899AABBCCDDEEFF";

  ASSERT_TRUE(pairing_policy::admit_pending_session(unique_id, certificate, salt, 0, false, false).accepted);
  ASSERT_FALSE(pairing_policy::admit_pending_session(unique_id, certificate, salt, pairing_policy::max_pending_sessions, false, false).accepted);
  ASSERT_FALSE(pairing_policy::admit_pending_session(unique_id, certificate, salt, pairing_policy::max_pending_sessions, true, false).accepted);
  // The same certificate may retry its own pending request without waiting for expiry.
  ASSERT_TRUE(pairing_policy::admit_pending_session(unique_id, certificate, salt, pairing_policy::max_pending_sessions, true, true).accepted);
  // Identity alone never bypasses the bound when nothing is being replaced.
  ASSERT_FALSE(pairing_policy::admit_pending_session(unique_id, certificate, salt, pairing_policy::max_pending_sessions, false, true).accepted);
  ASSERT_EQ(pairing_policy::max_pending_sessions, 1);
}

TEST(HttpPairingAdmission, PendingIdentityIsImmutableUntilCompletion) {
  constexpr std::string_view first_id = "client-1";
  constexpr std::string_view second_id = "client-2";
  constexpr std::string_view certificate = "AABB";
  constexpr std::string_view salt = "00112233445566778899AABBCCDDEEFF";

  ASSERT_FALSE(pairing_policy::admit_pending_session(second_id, certificate, salt, 1, false, false).accepted);
  ASSERT_FALSE(pairing_policy::admit_pending_session(first_id, "CCDD", "FFEEDDCCBBAA99887766554433221100", 1, true, false).accepted);
}

TEST(HttpPairingAdmission, RejectsMalformedOrOversizedFields) {
  constexpr std::string_view unique_id = "client-1";
  constexpr std::string_view certificate = "AABB";
  constexpr std::string_view salt = "00112233445566778899AABBCCDDEEFF";

  ASSERT_FALSE(pairing_policy::admit_pending_session("../client", certificate, salt, 0, false, false).accepted);
  ASSERT_FALSE(pairing_policy::admit_pending_session(unique_id, "not-hex", salt, 0, false, false).accepted);
  ASSERT_FALSE(pairing_policy::admit_pending_session(unique_id, certificate, "00", 0, false, false).accepted);
  ASSERT_FALSE(pairing_policy::valid_hex_field(std::string(pairing_policy::max_pairing_hex_field_length + 2, 'A'), 2));
}
