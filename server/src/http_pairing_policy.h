/**
 * @file src/http_pairing_policy.h
 * @brief Data-only pairing protocol decisions shared by NVHTTP and unit tests.
 */
#pragma once

#include <cstddef>
#include <string>
#include <string_view>

namespace nvhttp::pairing_policy {

  // The legacy GameStream PIN flow does not carry a server-generated request
  // identity into the administrator approval action. Exactly one immutable
  // pending session is therefore the only unambiguous safe admission model.
  inline constexpr std::size_t max_pending_sessions = 1;
  inline constexpr std::size_t max_unique_id_length = 128;
  inline constexpr std::size_t max_paired_client_name_length = 1024;
  inline constexpr std::size_t max_pairing_hex_field_length = 65536;

  struct admission_decision_t {
    bool accepted = false;
    std::string_view failure_message;
  };

  bool is_placeholder_client_name(std::string_view name);
  std::string display_client_name(std::string_view paired_name, std::string_view device_name, std::string_view host_name);

  bool valid_unique_id(std::string_view value);
  bool valid_hex_field(std::string_view value, std::size_t minimum, std::size_t maximum = max_pairing_hex_field_length);
  admission_decision_t admit_pending_session(
    std::string_view unique_id,
    std::string_view client_certificate_hex,
    std::string_view salt_hex,
    std::size_t pending_sessions,
    bool replacing_existing,
    bool same_identity
  );

}  // namespace nvhttp::pairing_policy
