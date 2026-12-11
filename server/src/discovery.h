/**
 * @file src/discovery.h
 * @brief Declarations for making the server reachable: mDNS publishing and UPnP port mapping.
 */
#pragma once

#include "rust.h"

namespace discovery {
  [[nodiscard]] rust_service_t publish_service();

  /**
   * @return Empty if UPnP is disabled in the configuration.
   */
  [[nodiscard]] rust_service_t map_ports();
}  // namespace discovery
