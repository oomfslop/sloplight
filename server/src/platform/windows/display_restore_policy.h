/**
 * @file src/platform/windows/display_restore_policy.h
 * @brief Pass the host state file to the standalone display helper.
 */
#pragma once

#include <filesystem>
#include <string>

namespace display_helper {
  inline std::wstring restore_state_file_argument(const std::filesystem::path &path) {
    // Quote according to Windows argv rules, including trailing backslashes.
    const auto argument = L"--restore-state-file=" + path.wstring();
    std::wstring quoted = L"\"";
    size_t backslashes = 0;
    for (const auto ch : argument) {
      if (ch == L'\\') {
        ++backslashes;
        continue;
      }
      quoted.append(backslashes * (ch == L'\"' ? 2 : 1), L'\\');
      if (ch == L'\"') quoted += L'\\';
      quoted += ch;
      backslashes = 0;
    }
    quoted.append(backslashes * 2, L'\\');
    quoted += L'\"';
    return quoted;
  }
}  // namespace display_helper
