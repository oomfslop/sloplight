/**
 * @file src/rust_desk.h
 * @brief The desk (app-window streaming) in crates/server: one private virtual display per client
 *        that mirrors the client's screen. Windows only.
 */
#pragma once

#include "rust.h"

extern "C" {
  // Brings windows a previous run left on a desk display that is gone back onto the primary one
  void rust_desk_rescue_windows();
  // On shutdown, once no request can open a desk
  void rust_desk_release_work_areas();
}
