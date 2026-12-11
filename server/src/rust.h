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

  struct rust_str_t {
    const char *data;
    std::size_t length;
  };

  struct rust_http_header_t {
    rust_str_t name;
    rust_str_t value;
  };

  struct rust_http_request_info_t {
    rust_str_t method;
    rust_str_t path;
    rust_str_t query;
    const rust_http_header_t *query_pairs;
    std::size_t query_pair_count;
    const rust_http_header_t *headers;
    std::size_t header_count;
    rust_str_t body;
    rust_str_t remote_address;
    std::uint16_t remote_port;
    rust_str_t local_address;
    std::uint16_t local_port;
    rust_str_t peer_certificate;
    std::uint64_t connection;
  };

  struct rust_http_request_t;
  using rust_http_done_t = void (*)(void *context, bool ok);
  // Returns null if the server can't start. Without a certificate it serves plain HTTP.
  // handle owns the request until rust_http_free; info is valid during the call only.
  void *rust_http_serve(const char *address, std::uint16_t port, const char *cert_pem, const char *key_pem, bool client_certificates, std::size_t max_body, void *context, void (*handle)(void *context, rust_http_request_t *request, const rust_http_request_info_t *info), void (*closed)(void *context, std::uint64_t connection));
  // The status, headers and close are used by the first call only. sent gets whether the data reached the connection.
  void rust_http_write(rust_http_request_t *request, std::uint16_t status, const rust_http_header_t *headers, std::size_t header_count, bool close, const char *data, std::size_t length, bool last, void *context, rust_http_done_t sent);
  bool rust_http_connected(const rust_http_request_t *request);
  // ended gets true after the timeout, false once the client is gone
  void rust_http_watch(const rust_http_request_t *request, std::uint64_t timeout_ms, void *context, rust_http_done_t ended);
  // Answers 500 if nothing was written
  void rust_http_free(rust_http_request_t *request);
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
