/**
 * @file src/app_catalog_policy.cpp
 * @brief Pure application artwork and lookup policy.
 */

#include "app_catalog_policy.h"

#include <algorithm>
#include <array>
#include <boost/crc.hpp>
#include <cctype>
#include <cstdint>
#include <filesystem>

namespace proc::catalog {
  namespace {
    std::string lowercase_extension(const std::string &path) {
      auto extension = std::filesystem::path(path).extension().string();
      std::transform(extension.begin(), extension.end(), extension.begin(), [](unsigned char ch) {
        return static_cast<char>(std::tolower(ch));
      });
      return extension;
    }

    bool is_strict_descendant(
      const std::filesystem::path &candidate,
      const std::filesystem::path &root) {
      const auto normalized_candidate = candidate.lexically_normal();
      const auto normalized_root = root.lexically_normal();
      if (!normalized_candidate.is_absolute() || !normalized_root.is_absolute()) {
        return false;
      }

      auto candidate_component = normalized_candidate.begin();
      for (auto root_component = normalized_root.begin();
           root_component != normalized_root.end();
           ++root_component, ++candidate_component) {
        if (candidate_component == normalized_candidate.end() ||
            *candidate_component != *root_component) {
          return false;
        }
      }
      return candidate_component != normalized_candidate.end();
    }
  }  // namespace

  bool has_png_signature(std::span<const std::uint8_t> bytes) {
    static constexpr std::array<std::uint8_t, 8> signature {0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a};
    return bytes.size() >= signature.size() && std::equal(signature.begin(), signature.end(), bytes.begin());
  }

  std::string asset_path(const std::string &assets_root, const std::string &relative_path) {
    return (std::filesystem::path(assets_root) / relative_path).string();
  }

  bool machine_image_path_is_confined(
    const std::string &image_path,
    const std::string &assets_root,
    const std::string &covers_root) {
    if (image_path.empty()) {
      return false;
    }

    const std::filesystem::path requested {image_path};
    if (requested.is_absolute()) {
      return is_strict_descendant(requested, assets_root) ||
             is_strict_descendant(requested, covers_root);
    }

    // Legacy Steam catalogs used this client-facing spelling even though the
    // installed file lives directly in the immutable assets root.
    if (requested == std::filesystem::path {"./assets/steam.png"}) {
      return true;
    }
    return is_strict_descendant(std::filesystem::path {assets_root} / requested,
                                assets_root);
  }

  std::string validate_image_path(
    std::string image_path,
    const std::string &assets_root,
    const std::string &default_image,
    const image_reader_t &read_image) {
    if (image_path.empty() || lowercase_extension(image_path) != ".png") {
      return default_image;
    }

    const auto asset_candidate = asset_path(assets_root, image_path);
    if (const auto bytes = read_image(asset_candidate)) {
      return has_png_signature(*bytes) ? asset_candidate : default_image;
    }
    if (image_path == "./assets/steam.png") {
      return asset_path(assets_root, "steam.png");
    }
    const auto bytes = read_image(image_path);
    return bytes && has_png_signature(*bytes) ? image_path : default_image;
  }

  std::optional<std::string> read_configured_image(
    const std::string &image_path,
    const std::string &assets_root,
    const image_reader_t &read_header,
    const image_content_reader_t &read_content
  ) {
    const auto path = validate_image_path(image_path, assets_root, {}, read_header);
    if (path.empty()) {
      return std::nullopt;
    }
    auto content = read_content(path);
    if (!content || content->size() > maximum_image_bytes || !has_png_signature(std::span<const std::uint8_t> {reinterpret_cast<const std::uint8_t *>(content->data()), content->size()})) {
      return std::nullopt;
    }
    return content;
  }

  std::string configured_image_version(
    const std::string &image_path,
    const std::string &assets_root,
    const std::string &art_version,
    const image_reader_t &read_header,
    const image_stamp_reader_t &read_stamp) {
    const auto path = validate_image_path(image_path, assets_root, {}, read_header);
    boost::crc_32_type crc;
    crc.process_bytes(art_version.data(), art_version.size());
    const char separator = '\0';
    crc.process_bytes(&separator, 1);
    const auto &identity = path.empty() ? image_path : path;
    crc.process_bytes(identity.data(), identity.size());
    const auto stamp = path.empty() ? std::nullopt : read_stamp(path);
    return std::to_string(crc.checksum()) + "-" + stamp.value_or("unavailable");
  }

  std::optional<std::size_t> resolve_app(
    const std::vector<app_identity_t> &apps,
    std::string app_id,
    const std::string &app_uuid) {
    if (!app_uuid.empty()) {
      for (std::size_t i = 0; i < apps.size(); ++i) {
        if (apps[i].uuid == app_uuid) {
          return i;
        }
      }
    }
    app_id.erase(app_id.begin(), std::find_if(app_id.begin(), app_id.end(), [](unsigned char ch) { return !std::isspace(ch); }));
    app_id.erase(std::find_if(app_id.rbegin(), app_id.rend(), [](unsigned char ch) { return !std::isspace(ch); }).base(), app_id.end());
    if (app_id.empty() || app_id == "0") {
      return std::nullopt;
    }
    for (std::size_t i = 0; i < apps.size(); ++i) {
      if (apps[i].id == app_id) {
        return i;
      }
    }
    std::optional<std::size_t> alias_match;
    for (std::size_t i = 0; i < apps.size(); ++i) {
      if (std::find(apps[i].aliases.begin(), apps[i].aliases.end(), app_id) == apps[i].aliases.end()) {
        continue;
      }
      if (alias_match) {
        return std::nullopt;
      }
      alias_match = i;
    }
    return alias_match;
  }
}  // namespace proc::catalog
