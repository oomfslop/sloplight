/**
 * @file tests/unit/test_http_pairing.cpp
 * @brief Test the data-only HTTP pairing policy used by src/nvhttp.cpp.
 */

#include "../tests_common.h"

#include <src/http_pairing_policy.h>

namespace pairing_policy = nvhttp::pairing_policy;

TEST(HttpPairingCertLogging, MissingSubjectNameIsEmptyInsteadOfCrashing) {
  ASSERT_EQ(pairing_policy::certificate_subject_name(std::nullopt), "");

  const std::optional<std::string_view> empty_subject {std::string_view {}};
  ASSERT_TRUE(empty_subject);
  ASSERT_EQ(pairing_policy::certificate_subject_name(empty_subject), "");
}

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

TEST(HttpPairingAuthorization, EveryEnabledPairedClientIsAuthorized) {
  const std::array clients {
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-a", true},
    pairing_policy::paired_client_record_view_t {"FDC285EF-3F84-B123-2690-6741DC8065F8", "cert-b", true},
    pairing_policy::paired_client_record_view_t {"60D4A3B6-F7FB-C52D-4D11-4B2585061298", "cert-c", true},
  };

  ASSERT_TRUE(pairing_policy::paired_client_state_valid(clients));
  const auto resolved = pairing_policy::resolve_paired_client(clients, "cert-c");
  ASSERT_EQ(resolved.status, pairing_policy::paired_client_resolution_e::authorized);
  ASSERT_EQ(resolved.index, 2u);
}

TEST(HttpPairingAuthorization, DisabledAndUnknownCertificatesAreRejected) {
  const std::array clients {
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-a", false},
  };

  ASSERT_EQ(
    pairing_policy::resolve_paired_client(clients, "cert-a").status,
    pairing_policy::paired_client_resolution_e::disabled
  );
  ASSERT_EQ(
    pairing_policy::resolve_paired_client(clients, "related-but-not-exact").status,
    pairing_policy::paired_client_resolution_e::unknown_certificate
  );
}

TEST(HttpPairingAuthorization, CertificateIdentityMatchIsExact) {
  const std::array clients {
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-a", true},
  };

  const auto exact_match = pairing_policy::resolve_paired_client(clients, "cert-a");
  ASSERT_EQ(exact_match.status, pairing_policy::paired_client_resolution_e::authorized);
  ASSERT_EQ(exact_match.index, 0u);

  const auto case_variant = pairing_policy::resolve_paired_client(clients, "CERT-A");
  ASSERT_EQ(case_variant.status, pairing_policy::paired_client_resolution_e::unknown_certificate);
}

TEST(HttpPairingAuthorization, ReauthorizesExistingCertificateWithoutReplacingItsRecord) {
  const std::array clients {
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-a", false},
  };

  const auto admission = pairing_policy::admit_paired_client(clients, "cert-a");
  ASSERT_EQ(admission.status, pairing_policy::paired_client_admission_e::reauthorize);
  ASSERT_EQ(admission.index, 0u);
}

TEST(HttpPairingAuthorization, AppendsNewCertificateUntilTheDatabaseIsFull) {
  const std::array clients {
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-a", true},
  };

  const auto admission = pairing_policy::admit_paired_client(clients, "cert-b");
  ASSERT_EQ(admission.status, pairing_policy::paired_client_admission_e::append);
  ASSERT_EQ(admission.index, 0u);

  std::vector<std::string> uuids;
  std::vector<std::string> certificates;
  std::vector<pairing_policy::paired_client_record_view_t> full;
  uuids.reserve(pairing_policy::max_paired_clients);
  certificates.reserve(pairing_policy::max_paired_clients);
  full.reserve(pairing_policy::max_paired_clients);
  for (std::size_t index = 0; index < pairing_policy::max_paired_clients; ++index) {
    const auto suffix = std::to_string(index);
    uuids.emplace_back(
      "00000000-0000-0000-0000-" + std::string(12 - suffix.size(), '0') + suffix
    );
    certificates.emplace_back("cert-" + suffix);
    full.push_back({uuids.back(), certificates.back(), true});
  }

  ASSERT_EQ(
    pairing_policy::admit_paired_client(full, certificates.front()).status,
    pairing_policy::paired_client_admission_e::reauthorize
  );
  ASSERT_EQ(
    pairing_policy::admit_paired_client(full, "new-certificate").status,
    pairing_policy::paired_client_admission_e::reject
  );
}

TEST(HttpPairingAuthorization, AmbiguousOrMalformedPairingStateFailsClosed) {
  const std::array duplicate_uuid {
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-a", true},
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-b", true},
  };
  const std::array duplicate_certificate {
    pairing_policy::paired_client_record_view_t {"2474C237-8089-AB2B-0793-E0367530227B", "cert-a", true},
    pairing_policy::paired_client_record_view_t {"FDC285EF-3F84-B123-2690-6741DC8065F8", "cert-a", true},
  };
  const std::array malformed_uuid {
    pairing_policy::paired_client_record_view_t {"not-a-uuid", "cert-a", true},
  };

  for (const auto status : {
         pairing_policy::resolve_paired_client(duplicate_uuid, "cert-a").status,
         pairing_policy::resolve_paired_client(duplicate_certificate, "cert-a").status,
         pairing_policy::resolve_paired_client(malformed_uuid, "cert-a").status,
       }) {
    ASSERT_EQ(status, pairing_policy::paired_client_resolution_e::invalid_state);
  }
}

TEST(HttpPairingAuthorization, PairingStateAndCertificateBoundsFailClosed) {
  std::vector<std::string> uuids;
  std::vector<std::string> certificates;
  std::vector<pairing_policy::paired_client_record_view_t> too_many;
  uuids.reserve(pairing_policy::max_paired_clients + 1);
  certificates.reserve(pairing_policy::max_paired_clients + 1);
  too_many.reserve(pairing_policy::max_paired_clients + 1);
  for (std::size_t index = 0; index <= pairing_policy::max_paired_clients; ++index) {
    const auto suffix = std::to_string(index);
    uuids.emplace_back(
      "00000000-0000-0000-0000-" + std::string(12 - suffix.size(), '0') + suffix
    );
    certificates.emplace_back("cert-" + suffix);
    too_many.push_back({uuids.back(), certificates.back(), true});
  }

  ASSERT_TRUE(pairing_policy::paired_client_state_valid(std::span {too_many}.first(pairing_policy::max_paired_clients)));
  ASSERT_FALSE(pairing_policy::paired_client_state_valid(too_many));

  const std::string oversized_certificate(pairing_policy::max_paired_certificate_length + 1, 'x');
  const std::array oversized {
    pairing_policy::paired_client_record_view_t {
      "2474C237-8089-AB2B-0793-E0367530227B",
      oversized_certificate,
      true,
    },
  };
  ASSERT_FALSE(pairing_policy::paired_client_state_valid(oversized));
}
