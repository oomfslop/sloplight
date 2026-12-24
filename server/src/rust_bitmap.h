/**
 * @file src/rust_bitmap.h
 * @brief Clipboard bitmaps in crates/server. Windows only.
 */
#pragma once

#include "rust.h"

extern "C" {
  // They write nothing if they fail
  void rust_bitmap_encode_png(void *hbitmap, void *context, rust_write_bytes_t write);
  // The contents of a CF_DIB
  void rust_bitmap_make_dib(const char *png, std::size_t length, void *context, rust_write_bytes_t write);
}
