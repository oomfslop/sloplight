/**
 * @file src/rust_web.h
 * @brief The web UI, GameStream server, pairing and tray parts of the server's Rust library.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Runs an offline recovery command of the process's command line and returns its exit code, -1 for
  // any other command line
  int rust_recovery_run();

  struct rust_tray_platform_t {
    void (*open_url)(const char *url);
    void (*restart)();
    void (*exit)(int code);
  };

  // icons: the folder of the icons on Windows, the prefix of their theme names on Linux
  void rust_tray_start(const rust_tray_platform_t *platform, const char *icons);
  void rust_tray_stop();
  void rust_tray_show_playing(const char *app);
  void rust_tray_show_pausing(const char *app);
  void rust_tray_show_vigem_missing();
}
