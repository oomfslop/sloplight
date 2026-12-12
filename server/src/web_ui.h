/**
 * @file src/web_ui.h
 * @brief The browser interface, built into the executable.
 */
#pragma once

#include "rust.h"

#include <span>

namespace web_ui {
  /**
   * @brief Every file of the built interface, sorted by path relative to its root ("index.html", "assets/app.js").
   */
  extern const std::span<const rust_web_file_t> files;
}  // namespace web_ui
