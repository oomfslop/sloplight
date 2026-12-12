#include "config_steam.h"

#include "config.h"
#include "confighttp.h"
#include "file_handler.h"
#include "platform/common.h"
#include "steam_artwork.h"
#include "steam_auto_sync.h"
#include "steam_integration.h"
#include "steam_sync_policy.h"

#include <nlohmann/json.hpp>

namespace config {
  steam_t steam;

  void apply_steam() {
    platf::steam::autosync::configure({
      .enabled = steam.enabled,
      .auto_sync = steam.auto_sync,
      .sync_all_installed = steam.sync_all_installed,
      .recent_games = steam.recent_games,
      .recent_max_age_days = steam.recent_max_age_days,
      .remove_uninstalled = steam.autosync_remove_uninstalled,
      .include_tools = steam.include_tools,
      .exclusions = steam.exclude_games_meta,
    });
    if (!steam.enabled || !steam.auto_sync) {
      return;
    }
    // Reconcile after the config is applied. Discovery is local and bounded;
    // failures are non-fatal because Steam is an optional installation on
    // Windows and may not have started yet.
    try {
      if (!platf::steam::available()) {
        return;
      }
      const auto path = config::stream.file_apps;
      std::lock_guard apps_lock {confighttp::apps_file_mutex()};
      const auto text = file_handler::read_file(path.c_str());
      if (text.empty()) {
        return;
      }
      auto root = nlohmann::json::parse(text);
      auto catalog = platf::steam::discover_catalog();
      auto games = platf::steam::sync::policy::select_games(
        catalog,
        steam.sync_all_installed,
        steam.recent_games,
        steam.recent_max_age_days,
        steam.exclude_games_meta,
        steam.include_tools
      );
      platf::steam::artwork::prepare(games, platf::appdata());
      const bool remove_missing = !steam.sync_all_installed || steam.autosync_remove_uninstalled;
      if (platf::steam::sync::policy::reconcile(root, games, remove_missing, steam.exclude_games_meta, steam.include_tools, steam.sync_all_installed ? "installed" : "recent")) {
        confighttp::refresh_client_apps_cache(root);
      }
    } catch (...) {
    }
  }
}  // namespace config
