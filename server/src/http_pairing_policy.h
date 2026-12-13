/**
 * @file src/http_pairing_policy.h
 * @brief Data-only pairing protocol decisions shared by NVHTTP and unit tests.
 */
#pragma once

#include <cstddef>
#include <string>
#include <string_view>

namespace nvhttp::pairing_policy {

  inline constexpr std::size_t max_paired_client_name_length = 1024;

  bool is_placeholder_client_name(std::string_view name);
  std::string display_client_name(std::string_view paired_name, std::string_view device_name, std::string_view host_name);

}  // namespace nvhttp::pairing_policy
