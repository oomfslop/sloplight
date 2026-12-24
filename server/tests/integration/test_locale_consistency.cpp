/**
 * @file tests/integration/test_locale_consistency.cpp
 * @brief Test locale JSON files against the backend locale configuration.
 */
#include "../tests_common.h"

#include <filesystem>
#include <format>
#include <set>
#include <string>
#include <vector>

#include <nlohmann/json.hpp>

#include "src/file_handler.h"

namespace {

namespace fs = std::filesystem;
using locale_set = std::set<std::string, std::less<>>;

locale_set get_available_locale_files() {
  locale_set locales;
  const fs::path locale_dir = "src_assets/common/assets/web/public/assets/locale";

  if (!fs::exists(locale_dir)) {
    return locales;
  }

  for (const auto &entry : fs::directory_iterator(locale_dir)) {
    if (entry.is_regular_file() && entry.path().extension() == ".json") {
      locales.insert(entry.path().stem().string());
    }
  }

  return locales;
}

bool is_valid_locale_file(const std::string &locale) {
  const std::string path = std::format("src_assets/common/assets/web/public/assets/locale/{}.json", locale);

  try {
    const auto parsed = nlohmann::json::parse(file_handler::read_file(path.c_str()));
    return parsed.is_object() && !parsed.empty();
  } catch (const nlohmann::json::parse_error &) {
    return false;
  }
}

}  // namespace

TEST(LocaleConsistency, LocaleFilesAreValidJson) {
  const auto locale_files = get_available_locale_files();
  ASSERT_FALSE(locale_files.empty());

  std::vector<std::string> invalid;
  for (const auto &locale : locale_files) {
    if (!is_valid_locale_file(locale)) {
      invalid.push_back(locale);
    }
  }

  if (!invalid.empty()) {
    std::string message = "Invalid locale JSON files:\n";
    for (const auto &locale : invalid) {
      message += std::format("  {}.json\n", locale);
    }
    FAIL() << message;
  }
}
