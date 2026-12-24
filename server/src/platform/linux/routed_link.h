/**
 * @file src/platform/linux/routed_link.h
 * @brief Outbound Ethernet speed for a Linux client route.
 */
#pragma once

#include "src/rust_linux_capture.h"

#include <boost/asio/ip/address.hpp>
#include <cstdint>
#include <string>

namespace platf {
  struct routed_link_info_t {
    std::uint32_t if_index = 0;
    std::string alias;
    std::uint64_t transmit_bps = 0;
  };

  /// Returns zero when the selected route is not an active full-duplex wired link.
  inline std::uint64_t routed_link_bps(const boost::asio::ip::address &source, const boost::asio::ip::address &target, routed_link_info_t *info = nullptr) {
    const auto to_rust = [](const boost::asio::ip::address &address) {
      const auto ipv6 = address.is_v4() ? boost::asio::ip::make_address_v6(boost::asio::ip::v4_mapped, address.to_v4()) : address.to_v6();
      return rust_address_t {ipv6.to_bytes(), static_cast<std::uint32_t>(ipv6.scope_id())};
    };
    routed_link_info_t found;
    found.transmit_bps = rust_get_routed_link(to_rust(source), to_rust(target), &found.if_index, &found.alias, [](void *context, const std::uint8_t *data, std::size_t length) {
      static_cast<std::string *>(context)->assign(reinterpret_cast<const char *>(data), length);
    });
    if (info) {
      *info = found;
    }
    return found.transmit_bps;
  }
}
