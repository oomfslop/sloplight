/**
 * @file src/http_pairing_policy.cpp
 * @brief Data-only pairing protocol decisions shared by NVHTTP and unit tests.
 */

#include "http_pairing_policy.h"

#include <algorithm>
#include <cctype>

namespace nvhttp::pairing_policy {

  namespace {
    std::string_view trim(std::string_view value) {
      const auto is_space = [](unsigned char character) {
        return std::isspace(character) != 0;
      };

      while (!value.empty() && is_space(static_cast<unsigned char>(value.front()))) {
        value.remove_prefix(1);
      }
      while (!value.empty() && is_space(static_cast<unsigned char>(value.back()))) {
        value.remove_suffix(1);
      }
      return value;
    }

    bool equals_ignore_case(std::string_view left, std::string_view right) {
      return left.size() == right.size() && std::equal(left.begin(), left.end(), right.begin(), [](unsigned char lhs, unsigned char rhs) {
        return std::tolower(lhs) == std::tolower(rhs);
      });
    }
  }  // namespace

  bool is_placeholder_client_name(const std::string_view name) {
    return equals_ignore_case(trim(name), "self");
  }

  std::string display_client_name(const std::string_view paired_name, const std::string_view device_name, const std::string_view host_name) {
    for (const auto name: {paired_name, device_name, host_name}) {
      const auto trimmed_name = trim(name);
      if (!trimmed_name.empty() && !is_placeholder_client_name(trimmed_name)) {
        return std::string {trimmed_name};
      }
    }
    return "Sunshine";
  }

}  // namespace nvhttp::pairing_policy
