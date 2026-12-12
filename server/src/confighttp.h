/**
 * @file src/confighttp.h
 * @brief Declarations for the configuration HTTP server.
 */
#pragma once

// standard includes
#include <chrono>
#include <filesystem>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <string_view>
#include <unordered_map>

// third-party includes
#include <nlohmann/json.hpp>

// local includes
#include "config_http_policy.h"
#include "http_server.h"


namespace confighttp {

  constexpr auto PORT_HTTPS = policy::https_port_offset;
  using resp_https_t = std::shared_ptr<http_server::response_t>;
  using req_https_t = std::shared_ptr<http_server::request_t>;

  std::string get_web_ui_url(std::string_view path = {});
  void start();

  struct relayed_response_t {
    int status = 502;
    http_server::headers_t headers;
    std::string body;
  };

  /**
   * @brief Serve a request to the web UI for a paired client with the admin grant,
   * signed in as the web UI user.
   * @param path_and_query Path on the web UI server, with its query string.
   * @param client_uuid Paired client the request comes from (one session per client).
   */
  relayed_response_t relay_admin_request(const std::string &method, const std::string &path_and_query, const http_server::headers_t &headers, const std::string &body, const std::string &client_uuid, const std::string &client_name);

  // Answers the request if it's refused
  bool authenticate(resp_https_t response, req_https_t request);

  void browseDirectory(resp_https_t response, req_https_t request);
  bool is_browsable_executable(const std::filesystem::directory_entry &entry, const std::filesystem::file_status &status);
  nlohmann::json build_browse_entries(const std::filesystem::path &dir_path, const std::string &type_str);
#ifdef _WIN32
  nlohmann::json get_windows_drives();
#endif

  // Writes the apps file and refreshes the client-visible app cache/list
  // Sorts entries by name for a stable UI.
  // Callers that perform a read-modify-write transaction should hold this
  // recursive mutex from the initial read through refresh.
  std::recursive_mutex &apps_file_mutex();
  void refresh_client_apps_cache(const nlohmann::json &file_tree);
  // Before the apps are loaded
  void init();

}  // namespace confighttp
