// Simple WIC-based image conversion helper for Windows
#pragma once

#include <string>

namespace platf::img {
  // Convert source image to PNG at dst path. Preserves pixel dimensions and sets 96 DPI.
  // Returns true on success.
  bool convert_to_png_96dpi(const std::wstring &src_path, const std::wstring &dst_path);

  /** Encode a bitmap to PNG bytes (straight-alpha BGRA). */
  bool encode_hbitmap_to_png_bytes(void *hbitmap, std::string &out_png);
  /** Decode an image (PNG, ...) to a 32bpp bottom-up CF_DIB: BITMAPINFOHEADER followed by BGRA rows. */
  bool decode_image_to_dib(const std::string &image, std::string &out_dib);
}  // namespace platf::img
