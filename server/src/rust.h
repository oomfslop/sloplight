/**
 * @file src/rust.h
 * @brief Declarations for the parts of the server written in Rust (crates/server).
 */
#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>

extern "C" {
  struct rust_port_mapping_t {
    const char *description;
    std::uint16_t port;
    bool tcp;
  };

  void rust_set_logger(void (*write)(int severity, const char *message, std::size_t length));
  void *rust_publish_service(const char *name, const char *host_name, std::uint16_t port);
  void *rust_map_ports(const rust_port_mapping_t *mappings, std::size_t count, bool open_ipv6);
  void rust_stop_service(void *service);
}

struct rust_service_deleter_t {
  void operator()(void *service) const {
    rust_stop_service(service);
  }
};

using rust_service_t = std::unique_ptr<void, rust_service_deleter_t>;
