// Simple WIC-based image conversion helper for Windows
#pragma once

#include <string>

namespace platf::img {
  // Convert source image to PNG at dst path. Preserves pixel dimensions and sets 96 DPI.
  // Returns true on success.
  bool convert_to_png_96dpi(const std::wstring &src_path, const std::wstring &dst_path);

  /** Encode a window/class icon to PNG bytes (straight-alpha BGRA). */
  bool encode_hicon_to_png_bytes(void *hicon, std::string &out_png);
  bool encode_hbitmap_to_png_bytes(void *hbitmap, std::string &out_png);
  /** Decode an image (PNG, ...) to a 32bpp bottom-up CF_DIB: BITMAPINFOHEADER followed by BGRA rows. */
  bool decode_image_to_dib(const std::string &image, std::string &out_dib);

  // Extract the largest icon embedded in an executable/DLL and write it as a 96 DPI PNG.
  // out_native_size receives the icon's native pixel dimension. Returns false when the file
  // has no icon resources or extraction fails.
  bool extract_largest_icon_png(const std::wstring &exe_path, const std::wstring &dst_path, int &out_native_size);
}  // namespace platf::img
