/**
 * @file src/rust.h
 * @brief Declarations for the parts of the server written in Rust (crates/server).
 */
#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <string>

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

  using rust_write_bytes_t = void (*)(void *context, const std::uint8_t *data, std::size_t length);
  bool rust_create_credentials(const char *common_name, void *certificate, void *key, rust_write_bytes_t write);

  struct rust_pairing_t;
  rust_pairing_t *rust_pairing_new(const std::uint8_t *salt, const char *pin);
  void rust_pairing_free(rust_pairing_t *pairing);
  // Each step returns a static error message or null, and passes its answer to write.
  const char *rust_pairing_answer_client_challenge(rust_pairing_t *pairing, const std::uint8_t *challenge, std::size_t length, const char *server_cert_pem, void *context, rust_write_bytes_t write);
  const char *rust_pairing_answer_server_challenge_response(rust_pairing_t *pairing, const std::uint8_t *response, std::size_t length, const char *server_key_pem, void *context, rust_write_bytes_t write);
  const char *rust_pairing_check_client_pairing_secret(rust_pairing_t *pairing, const std::uint8_t *secret, std::size_t length, const char *client_cert_pem, bool *paired);
}

inline void rust_write_string(void *context, const std::uint8_t *data, std::size_t length) {
  static_cast<std::string *>(context)->assign(reinterpret_cast<const char *>(data), length);
}

struct rust_service_deleter_t {
  void operator()(void *service) const {
    rust_stop_service(service);
  }
};

using rust_service_t = std::unique_ptr<void, rust_service_deleter_t>;

struct rust_pairing_deleter_t {
  void operator()(rust_pairing_t *pairing) const {
    rust_pairing_free(pairing);
  }
};
