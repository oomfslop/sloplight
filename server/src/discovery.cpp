/**
 * @file src/discovery.cpp
 * @brief Definitions for making the server reachable: mDNS publishing and UPnP port mapping.
 */
#include "discovery.h"

#include "rust.h"
#include "confighttp.h"
#include "network.h"
#include "nvhttp.h"
#include "platform/common.h"
#include "rtsp.h"
#include "stream.h"

#include <vector>

namespace discovery {
  rust_service_t publish_service() {
    const auto host_name = platf::get_host_name();
    return rust_service_t {rust_publish_service(net::mdns_instance_name(host_name).c_str(), host_name.c_str(), net::map_port(nvhttp::PORT_HTTP))};
  }

  rust_service_t map_ports() {
    if (!(config::sunshine.flags >> config::flag::UPNP & 1)) {
      return nullptr;
    }

    std::vector<rust_port_mapping_t> mappings {
      {"Sunshine - RTSP", net::map_port(rtsp_stream::RTSP_SETUP_PORT), true},
      {"Sunshine - Video", net::map_port(stream::VIDEO_STREAM_PORT), false},
      {"Sunshine - Audio", net::map_port(stream::AUDIO_STREAM_PORT), false},
      {"Sunshine - Control", net::map_port(stream::CONTROL_PORT), false},
      {"Sunshine - Client HTTP", net::map_port(nvhttp::PORT_HTTP), true},
      {"Sunshine - Client HTTPS", net::map_port(nvhttp::PORT_HTTPS), true},
    };

    // Only map port for the Web Manager if it is configured to accept connection from WAN
    if (net::from_enum_string(config::nvhttp.origin_web_ui_allowed) > net::LAN) {
      mappings.push_back({"Sunshine - Configuration API", net::map_port(confighttp::PORT_HTTPS), true});
    }

    const bool open_ipv6 = net::af_from_enum_string(config::sunshine.address_family) == net::af_e::BOTH;
    return rust_service_t {rust_map_ports(mappings.data(), mappings.size(), open_ipv6)};
  }
}  // namespace discovery
