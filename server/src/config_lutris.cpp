#include "config_lutris.h"

#include "config.h"
#include "confighttp.h"
#include "file_handler.h"
#include "lutris_artwork.h"
#include "lutris_auto_sync.h"
#include "lutris_integration.h"
#include "lutris_sync_policy.h"
#include "platform/common.h"

#include <nlohmann/json.hpp>

namespace config {
  lutris_t lutris;

  void apply_lutris() {
    platf::lutris::autosync::configure({
      .enabled = lutris.enabled,
      .auto_sync = lutris.auto_sync,
      .remove_uninstalled = lutris.autosync_remove_uninstalled,
      .include_steam = lutris.include_steam,
      .exclusions = lutris.exclude_games_meta,
    });
    if (!lutris.enabled || !lutris.auto_sync) return;
    try {
      if (!platf::lutris::discovery_ready()) return;
      auto games = platf::lutris::discover();
      platf::lutris::artwork::prepare(games, platf::appdata());
      std::lock_guard apps_lock {confighttp::apps_file_mutex()};
      const auto contents = file_handler::read_file(stream.file_apps.c_str());
      if (contents.empty()) return;
      auto root = nlohmann::json::parse(contents);
      if (platf::lutris::sync::policy::reconcile(root, games, lutris.autosync_remove_uninstalled,
                                                  lutris.exclude_games_meta, lutris.include_steam)) {
        confighttp::refresh_client_apps_cache(root);
      }
    } catch (...) {
    }
  }
}  // namespace config
