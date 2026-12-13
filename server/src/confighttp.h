/**
 * @file src/confighttp.h
 * @brief Declarations for the configuration HTTP server.
 */
#pragma once

// standard includes
#include <mutex>
#include <string>
#include <string_view>

// third-party includes
#include <nlohmann/json.hpp>

// local includes
#include "config_http_policy.h"
#include "http_server.h"

namespace confighttp {

  constexpr auto PORT_HTTPS = policy::https_port_offset;

  std::string get_web_ui_url(std::string_view path = {});
  // Before the apps are loaded
  void init();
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

  // Writes the apps file and refreshes the client-visible app cache/list
  // Sorts entries by name for a stable UI.
  // Callers that perform a read-modify-write transaction should hold this
  // recursive mutex from the initial read through refresh.
  std::recursive_mutex &apps_file_mutex();
  void refresh_client_apps_cache(const nlohmann::json &file_tree);

  // Web UI queries take the query parameters of a GET as a JSON object, else the request body,
  // and throw the message of a bad request.
  nlohmann::json get_steam_status(const std::string &input);
  nlohmann::json get_steam_games(const std::string &input);
  nlohmann::json sync_steam(const std::string &input);
  nlohmann::json launch_steam(const std::string &input);
  nlohmann::json get_lutris_status(const std::string &input);
  nlohmann::json get_lutris_games(const std::string &input);
  nlohmann::json sync_lutris(const std::string &input);
  nlohmann::json launch_lutris(const std::string &input);
#if defined(_WIN32) || defined(__linux__)
  nlohmann::json get_frame_limiter(const std::string &input);
#endif
#ifdef _WIN32
  nlohmann::json get_rtss(const std::string &input);
  nlohmann::json get_lossless_scaling(const std::string &input);
#endif

}  // namespace confighttp
