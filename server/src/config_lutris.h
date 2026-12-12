/** @file src/config_lutris.h */
#pragma once

#include "config_steam.h"

#include <string>
#include <vector>

namespace config {
  struct lutris_t {
    bool enabled = true;
    bool auto_sync = true;
    bool autosync_remove_uninstalled = true;
    bool include_steam = false;
    std::vector<std::string> exclude_games;
    std::vector<id_name_t> exclude_games_meta;
  };

  extern lutris_t lutris;
  void apply_lutris();
}  // namespace config
