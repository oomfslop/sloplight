/** @file src/config_steam.h */
#pragma once

#include <string>
#include <vector>

namespace config {
  struct id_name_t {
    std::string id;
    std::string name;
  };

  struct steam_t {
    bool enabled = false;
    bool auto_sync = false;
    bool sync_all_installed = false;
    int recent_games = 10;
    int recent_max_age_days = 30;
    bool autosync_remove_uninstalled = true;
    // Compatibility/runtime manifests are excluded by default. This opt-in
    // exists for users who intentionally expose Steam tools in their catalog.
    bool include_tools = false;
    std::vector<std::string> exclude_games;
    std::vector<id_name_t> exclude_games_meta;
  };

  extern steam_t steam;

  void apply_steam();
}  // namespace config
