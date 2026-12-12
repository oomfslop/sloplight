/**
 * @file src/http_server.cpp
 * @brief HTTP and HTTPS servers on the Rust transport, with regex routes.
 */
#include "http_server.h"

#include "logging.h"

#include <algorithm>
#include <cctype>
#include <iterator>

namespace http_server {
  namespace {
    std::string to_string(const rust_str_t &value) {
      return {value.data, value.length};
    }

    boost::asio::ip::tcp::endpoint create_endpoint(const rust_str_t &address, std::uint16_t port) {
      boost::system::error_code ec;
      return {boost::asio::ip::make_address(to_string(address), ec), port};
    }

    template<class Callback>
    void call_once(void *context, bool value) {
      std::unique_ptr<Callback> callback {static_cast<Callback *>(context)};
      (*callback)(value);
    }
  }  // namespace

  std::size_t case_insensitive_hash::operator()(const std::string &value) const {
    std::size_t hash = 0;
    for (const auto c : value) {
      hash ^= std::hash<int> {}(std::tolower(static_cast<unsigned char>(c))) + 0x9e3779b9 + (hash << 6) + (hash >> 2);
    }
    return hash;
  }

  bool case_insensitive_equal::operator()(const std::string &a, const std::string &b) const {
    return std::ranges::equal(a, b, [](unsigned char x, unsigned char y) {
      return std::tolower(x) == std::tolower(y);
    });
  }

  request_t::request_t(request_handle_t handle, const rust_http_request_info_t &info, std::shared_ptr<connection_contexts_t> contexts):
      method(to_string(info.method)),
      path(to_string(info.path)),
      query_string(to_string(info.query)),
      content(to_string(info.body)),
      peer_certificate(to_string(info.peer_certificate)),
      handle(std::move(handle)),
      contexts(std::move(contexts)),
      connection(info.connection),
      remote(create_endpoint(info.remote_address, info.remote_port)),
      local(create_endpoint(info.local_address, info.local_port)) {
    for (std::size_t i = 0; i < info.header_count; ++i) {
      header.emplace(to_string(info.headers[i].name), to_string(info.headers[i].value));
    }
    for (std::size_t i = 0; i < info.query_pair_count; ++i) {
      query.emplace(to_string(info.query_pairs[i].name), to_string(info.query_pairs[i].value));
    }
  }

  std::shared_ptr<void> request_t::get_connection_context() const {
    std::lock_guard lock {contexts->mutex};
    const auto it = contexts->values.find(connection);
    return it == contexts->values.end() ? nullptr : it->second;
  }

  void request_t::set_connection_context(std::shared_ptr<void> context) {
    std::lock_guard lock {contexts->mutex};
    if (context) {
      contexts->values[connection] = std::move(context);
    } else {
      contexts->values.erase(connection);
    }
  }

  bool request_t::connected() const {
    return rust_http_connected(handle.get());
  }

  void request_t::watch(std::chrono::milliseconds timeout, std::function<void(bool expired)> ended) const {
    using callback_t = std::function<void(bool)>;
    rust_http_watch(handle.get(), std::max<std::int64_t>(timeout.count(), 0), new callback_t(std::move(ended)), call_once<callback_t>);
  }

  response_t::~response_t() {
    if (status) {
      flush(true, {});
    }
  }

  void response_t::write(int status, const headers_t &headers) {
    write(status, std::string_view {}, headers);
  }

  void response_t::write(int status, std::string_view content, const headers_t &headers) {
    this->status = status;
    this->headers = headers;
    body.append(content);
  }

  void response_t::write(int status, std::istream &content, const headers_t &headers) {
    write(status, headers);
    body.append(std::istreambuf_iterator<char>(content), {});
  }

  void response_t::send(std::function<void(bool sent)> callback) {
    flush(false, std::move(callback));
  }

  void response_t::flush(bool last, std::function<void(bool sent)> callback) {
    std::vector<rust_http_header_t> raw_headers;
    raw_headers.reserve(headers.size());
    for (const auto &[name, value] : headers) {
      raw_headers.push_back({{name.data(), name.size()}, {value.data(), value.size()}});
    }
    using callback_t = std::function<void(bool)>;
    auto *context = callback ? new callback_t(std::move(callback)) : nullptr;
    rust_http_write(handle.get(), static_cast<std::uint16_t>(status), raw_headers.data(), raw_headers.size(), close_connection_after_response, body.data(), body.size(), last, context, context ? call_once<callback_t> : nullptr);
    body.clear();
  }

  bool server_t::start(const std::string &address, std::uint16_t port, std::size_t max_body, const char *cert_pem, const char *key_pem, bool client_certificates, rust_http_route_t route) {
    routes.clear();
    for (const auto &[pattern, methods] : resource) {
      routes.emplace_back(std::regex(pattern), &methods);
    }
    service.reset(rust_http_serve(address.c_str(), port, cert_pem, key_pem, client_certificates, max_body, this, route, handle, close));
    return service != nullptr;
  }

  void server_t::stop() {
    service.reset();
  }

  void server_t::handle(void *context, rust_http_request_t *raw_request, const rust_http_request_info_t *info) {
    auto *server = static_cast<server_t *>(context);
    request_handle_t handle {raw_request, rust_http_free};
    auto request = std::make_shared<request_t>(handle, *info, server->contexts);
    auto response = std::make_shared<response_t>(std::move(handle));
    try {
      server->dispatch(response, request);
    } catch (const std::exception &e) {
      BOOST_LOG(error) << "HTTP handler for " << request->path << " failed: " << e.what();
    } catch (...) {
      BOOST_LOG(error) << "HTTP handler for " << request->path << " failed";
    }
  }

  void server_t::close(void *context, std::uint64_t connection) {
    auto *server = static_cast<server_t *>(context);
    std::shared_ptr<void> released;
    std::lock_guard lock {server->contexts->mutex};
    if (const auto it = server->contexts->values.find(connection); it != server->contexts->values.end()) {
      released = std::move(it->second);
      server->contexts->values.erase(it);
    }
  }

  void server_t::dispatch(const std::shared_ptr<response_t> &response, const std::shared_ptr<request_t> &request) {
    if (admit && !admit(response, request)) {
      return;
    }
    for (const auto &[regex, methods] : routes) {
      const auto handler = methods->find(request->method);
      if (handler != methods->end() && std::regex_match(request->path, request->path_match, regex)) {
        handler->second(response, request);
        return;
      }
    }
    if (const auto handler = default_resource.find(request->method); handler != default_resource.end()) {
      handler->second(response, request);
    }
  }
}  // namespace http_server
