/**
 * @file src/http_server.h
 * @brief HTTP and HTTPS servers on the Rust transport, with regex routes.
 */
#pragma once

#include "rust.h"

#include <boost/asio/ip/tcp.hpp>
#include <chrono>
#include <cstdint>
#include <functional>
#include <istream>
#include <map>
#include <memory>
#include <mutex>
#include <regex>
#include <sstream>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

namespace http_server {
  struct case_insensitive_hash {
    std::size_t operator()(const std::string &value) const;
  };

  struct case_insensitive_equal {
    bool operator()(const std::string &a, const std::string &b) const;
  };

  using headers_t = std::unordered_multimap<std::string, std::string, case_insensitive_hash, case_insensitive_equal>;

  struct connection_contexts_t {
    std::mutex mutex;
    std::unordered_map<std::uint64_t, std::shared_ptr<void>> values;
  };

  using request_handle_t = std::shared_ptr<rust_http_request_t>;

  class request_t {
  public:
    struct content_t: std::istringstream {
      using std::istringstream::istringstream;

      std::string string() const {
        return str();
      }

      std::size_t size() const {
        return str().size();
      }
    };

    request_t(request_handle_t handle, const rust_http_request_info_t &info, std::shared_ptr<connection_contexts_t> contexts);

    std::string method;
    std::string path;
    std::string query_string;
    headers_t header;
    content_t content;
    std::smatch path_match;
    std::string peer_certificate;

    headers_t parse_query_string() const {
      return query;
    }

    boost::asio::ip::tcp::endpoint remote_endpoint() const {
      return remote;
    }

    boost::asio::ip::tcp::endpoint local_endpoint() const {
      return local;
    }

    std::shared_ptr<void> get_connection_context() const;
    void set_connection_context(std::shared_ptr<void> context);
    bool connected() const;

    rust_http_request_t *get_handle() const {
      return handle.get();
    }

    void watch(std::chrono::milliseconds timeout, std::function<void(bool expired)> ended) const;

  private:
    request_handle_t handle;
    headers_t query;
    std::shared_ptr<connection_contexts_t> contexts;
    std::uint64_t connection;
    boost::asio::ip::tcp::endpoint remote;
    boost::asio::ip::tcp::endpoint local;
  };

  class response_t {
  public:
    explicit response_t(request_handle_t handle):
        handle(std::move(handle)) {}

    ~response_t();

    void write(int status = 200, const headers_t &headers = {});
    void write(int status, std::string_view content, const headers_t &headers = {});
    void write(int status, std::istream &content, const headers_t &headers = {});

    void write(std::string_view content, const headers_t &headers = {}) {
      write(200, content, headers);
    }

    void write(const headers_t &headers) {
      write(200, headers);
    }

    void write(const char *data, std::size_t size) {
      body.append(data, size);
    }

    void send(std::function<void(bool sent)> callback = {});

    bool close_connection_after_response = false;

  private:
    void flush(bool last, std::function<void(bool sent)> callback);

    request_handle_t handle;
    int status = 0;
    headers_t headers;
    std::string body;
  };

  using handler_t = std::function<void(std::shared_ptr<response_t>, std::shared_ptr<request_t>)>;

  class server_t {
  public:
    std::map<std::string, std::map<std::string, handler_t>> resource;
    std::map<std::string, handler_t> default_resource;
    std::function<bool(const std::shared_ptr<response_t> &, const std::shared_ptr<request_t> &)> admit;

    bool start(const std::string &address, std::uint16_t port, std::size_t max_body, const char *cert_pem = nullptr, const char *key_pem = nullptr, bool client_certificates = false, rust_http_route_t route = nullptr);
    void stop();

  private:
    static void handle(void *context, rust_http_request_t *request, const rust_http_request_info_t *info);
    static void close(void *context, std::uint64_t connection);
    void dispatch(const std::shared_ptr<response_t> &response, const std::shared_ptr<request_t> &request);

    std::vector<std::pair<std::regex, const std::map<std::string, handler_t> *>> routes;
    std::shared_ptr<connection_contexts_t> contexts = std::make_shared<connection_contexts_t>();
    rust_service_t service;
  };
}  // namespace http_server
