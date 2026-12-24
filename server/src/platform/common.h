/**
 * @file src/platform/common.h
 * @brief Declarations for common platform specific utilities.
 */
#pragma once

// standard includes
#include <filesystem>
#include <memory>
#include <string>
#include <vector>

// local includes
#include "src/logging.h"
#include "src/rust.h"

using namespace std::literals;

namespace platf {
  class deinit_t {
  public:
    virtual ~deinit_t() = default;
  };

  std::filesystem::path appdata();

  /**
   * @brief Name the current thread for use with development tools.
   * @note On Linux this will be truncated after 15 characters.
   */
  void set_thread_name(const std::string &name);

  void restart();

  /**
   * @brief Open a url in the default web browser.
   * @param url The url to open.
   */
  void open_url(const std::string &url);

  [[nodiscard]] std::unique_ptr<deinit_t> init();

  /**
   * @brief Returns the current computer name in UTF-8.
   * @return Computer name or a placeholder upon failure.
   */
  std::string get_host_name();

  // The gamepad setting's values, the default one first
  std::vector<std::string> supported_gamepads();
}  // namespace platf
