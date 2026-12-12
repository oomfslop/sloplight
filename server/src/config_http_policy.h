/**
 * @file src/config_http_policy.h
 * @brief Pure decisions used by the configuration HTTP API.
 */
#pragma once

#include <cstdint>
#include <set>
#include <string>
#include <string_view>
#include <vector>

namespace confighttp::policy {
  inline constexpr int https_port_offset = 1;

  std::string get_web_ui_host_for_local_open(std::string_view bind_address, bool prefer_ipv4_loopback);
  std::string make_web_ui_url(std::string_view host, std::uint16_t port, std::string_view path = {});
}  // namespace confighttp::policy
