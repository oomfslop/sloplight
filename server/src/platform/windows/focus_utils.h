#pragma once

#include <functional>
#include <string>
#include <vector>
#include <winsock2.h>
#include <windows.h>

namespace platf::focus {

  HWND find_main_window_for_pid(DWORD pid);
  bool try_focus_hwnd(HWND hwnd);
  bool confirm_foreground_pid(DWORD pid);
  HWND find_foreground_game_window(const std::vector<HWND> &windows);

  // Existing process/path and visible top-level window eligibility, without
  // blocking discovery.
  std::vector<HWND> discover_game_windows(const std::wstring &install_dir);
  std::string window_identity(HWND window);
  bool focus_game_window(HWND window, std::function<bool()> cancel = {});

  bool get_process_image_path(DWORD pid, std::wstring &out);

}  // namespace platf::focus
