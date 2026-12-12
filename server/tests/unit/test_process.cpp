/**
 * @file tests/unit/test_process.cpp
 * @brief Deterministic application catalog, artwork, and lifecycle policy tests.
 */
#include "../tests_common.h"

#include <src/app_display_policy.h>
#include <src/app_catalog_policy.h>
#include <src/deferred_action.h>

#include <algorithm>
#include <filesystem>
#include <map>

namespace {
  using proc::catalog::app_identity_t;
  using proc::display_policy::app_override_e;

  TEST(ProcessDisplayPolicy, GlobalVirtualModeIsInheritedWithoutAppOverride) {
    EXPECT_TRUE(proc::display_policy::resolve_virtual_display_request(true, app_override_e::inherit));
  }

  TEST(ProcessDisplayPolicy, ExplicitPhysicalAppOverrideWinsOverGlobalVirtualMode) {
    EXPECT_FALSE(proc::display_policy::resolve_virtual_display_request(true, app_override_e::physical));
  }

  TEST(ProcessDisplayPolicy, ExplicitVirtualAppOverrideWinsOverGlobalPhysicalMode) {
    EXPECT_TRUE(proc::display_policy::resolve_virtual_display_request(false, app_override_e::virtual_display));
  }

  proc::catalog::byte_buffer_t png(std::uint8_t payload = 0) {
    return {0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, payload};
  }

  struct fake_images_t {
    std::map<std::string, proc::catalog::byte_buffer_t> files;

    std::optional<proc::catalog::byte_buffer_t> read(const std::string &path) const {
      const auto found = files.find(path);
      return found == files.end() ? std::nullopt : std::optional {found->second};
    }
  };

  TEST(ProcessLifecycle, DeferredActionPersistsUntilConsumedOrCleared) {
    lifecycle::deferred_action_t action;
    action.defer();
    EXPECT_TRUE(action.consume());
    EXPECT_FALSE(action.consume());

    action.defer();
    action.clear();
    EXPECT_FALSE(action.consume());
  }

  TEST(ProcessArtwork, PngSignatureRequiresAllEightBytes) {
    EXPECT_TRUE(proc::catalog::has_png_signature(png()));
    EXPECT_FALSE(proc::catalog::has_png_signature({}));
    EXPECT_FALSE(proc::catalog::has_png_signature(proc::catalog::byte_buffer_t {0x89, 0x50, 0x4e, 0x47}));
    EXPECT_FALSE(proc::catalog::has_png_signature(proc::catalog::byte_buffer_t(8, 0)));
  }

  TEST(ProcessArtwork, ValidationUsesInjectedAssetsAndNeverTouchesDisk) {
    const std::string assets = "virtual-assets";
    const std::string fallback = "virtual-assets/box.png";
    const auto asset_cover = proc::catalog::asset_path(assets, "cover.png");
    fake_images_t images {{{asset_cover, png(1)}, {"custom.PNG", png(2)}, {"bad.png", {1, 2, 3}}}};
    const auto read = [&](const std::string &path) { return images.read(path); };

    EXPECT_EQ(proc::catalog::validate_image_path("", assets, fallback, read), fallback);
    EXPECT_EQ(proc::catalog::validate_image_path("cover.jpg", assets, fallback, read), fallback);
    EXPECT_EQ(proc::catalog::validate_image_path("missing.png", assets, fallback, read), fallback);
    EXPECT_EQ(proc::catalog::validate_image_path("bad.png", assets, fallback, read), fallback);
    EXPECT_EQ(proc::catalog::validate_image_path("cover.png", assets, fallback, read), asset_cover);
    EXPECT_EQ(proc::catalog::validate_image_path("custom.PNG", assets, fallback, read), "custom.PNG");
    EXPECT_EQ(
      proc::catalog::validate_image_path("./assets/steam.png", assets, fallback, read),
      proc::catalog::asset_path(assets, "steam.png"));
  }

  TEST(ProcessArtwork, MachinePathsStayInsideImmutableAssetsOrSharedCovers) {
    const auto fixture_root = std::filesystem::temp_directory_path() / "vibeshine-artwork-policy";
    const std::string assets = (fixture_root / "assets").string();
    const std::string covers = (fixture_root / "covers").string();

    EXPECT_TRUE(proc::catalog::machine_image_path_is_confined("desktop.png", assets, covers));
    EXPECT_TRUE(proc::catalog::machine_image_path_is_confined("./assets/steam.png", assets, covers));
    EXPECT_TRUE(proc::catalog::machine_image_path_is_confined(
      (std::filesystem::path(assets) / "remote-session/input.png").string(), assets, covers));
    EXPECT_TRUE(proc::catalog::machine_image_path_is_confined(
      (std::filesystem::path(covers) / "game.png").string(), assets, covers));
    EXPECT_FALSE(proc::catalog::machine_image_path_is_confined(
      covers, assets, covers));
    EXPECT_FALSE(proc::catalog::machine_image_path_is_confined(
      (std::filesystem::path(covers) / "../../secrets.png").string(), assets, covers));
    EXPECT_FALSE(proc::catalog::machine_image_path_is_confined(
      "../../home/chasep/.config/vibeshine/secret.png", assets, covers));
    EXPECT_FALSE(proc::catalog::machine_image_path_is_confined(
      "/home/chasep/custom.png", assets, covers));
  }

  TEST(ProcessArtwork, ConfiguredPreviewUsesTheClientPngPathAndBytes) {
    const std::string assets = "virtual-assets";
    const auto cover = proc::catalog::asset_path(assets, "cover.png");
    const auto box = proc::catalog::asset_path(assets, "box.png");
    const auto steam = proc::catalog::asset_path(assets, "steam.png");
    fake_images_t images {{{cover, png(1)}, {"custom.PNG", png(2)}, {box, png(3)}, {steam, png(4)}}};
    const auto read = [&](const std::string &path) {
      return images.read(path);
    };
    const auto content = [&](const std::string &path) -> std::optional<std::string> {
      const auto bytes = images.read(path);
      if (!bytes) {
        return std::nullopt;
      }
      return std::string(bytes->begin(), bytes->end());
    };

    for (const auto &path : {"cover.png", "custom.PNG", "box.png", "./assets/steam.png"}) {
      const auto client_path = proc::catalog::validate_image_path(path, assets, "fallback", read);
      EXPECT_EQ(proc::catalog::read_configured_image(path, assets, read, content), content(client_path));
    }
  }

  TEST(ProcessArtwork, ConfiguredPreviewRejectsBrowserOnlyArtworkWithoutSubstitution) {
    const std::string assets = "virtual-assets";
    const auto box = proc::catalog::asset_path(assets, "box.png");
    fake_images_t images {{{box, png()}, {"cover.jpg", {0xff, 0xd8, 0xff, 0xe0}}, {"renamed.png", {0xff, 0xd8, 0xff, 0xe0}}, {"truncated.png", {0x89, 0x50, 0x4e, 0x47}}, {"covers/game.png", png()}, {"config/relative.png", png()}}};
    const auto read = [&](const std::string &path) {
      return images.read(path);
    };
    int complete_reads = 0;
    const auto content = [&](const std::string &) -> std::optional<std::string> {
      ++complete_reads;
      return "unexpected read";
    };

    for (const auto &path : {"", "missing.png", "cover.jpg", "renamed.png", "truncated.png", "relative.png"}) {
      EXPECT_EQ(proc::catalog::validate_image_path(path, assets, box, read), box);
      EXPECT_FALSE(proc::catalog::read_configured_image(path, assets, read, content));
    }
    EXPECT_EQ(complete_reads, 0);
  }

  TEST(ProcessArtwork, ConfiguredPreviewRechecksCompleteBytesAndTheSizeLimit) {
    const auto header = png();
    const auto read_header = [&](const std::string &) {
      return std::optional {header};
    };
    std::optional<std::string> bytes;
    const auto content = [&](const std::string &) {
      return bytes;
    };
    const auto preview = [&] {
      return proc::catalog::read_configured_image("cover.png", "virtual-assets", read_header, content);
    };

    EXPECT_FALSE(preview());  // Disappeared after header validation.
    bytes = std::string(8, 'x');
    EXPECT_FALSE(preview());  // Replaced after header validation.
    bytes = std::string(header.begin(), header.begin() + 4);
    EXPECT_FALSE(preview());
    bytes = std::string(proc::catalog::maximum_image_bytes, 'x');
    std::copy(header.begin(), header.end(), bytes->begin());
    EXPECT_EQ(preview(), bytes);
    bytes->push_back('x');
    EXPECT_FALSE(preview());
  }

  TEST(ProcessArtwork, ConfiguredPreviewKeepsRuntimeReaderRestrictions) {
    const auto root = std::filesystem::temp_directory_path() / "vibeshine-preview-policy";
    const std::string assets = (root / "assets").string();
    const std::string covers = (root / "covers").string();
    const auto header = png();
    const auto confined = [&](const std::string &path) {
      return proc::catalog::machine_image_path_is_confined(path, assets, covers);
    };
    const auto read_header = [&](const std::string &path) -> std::optional<proc::catalog::byte_buffer_t> {
      return confined(path) ? std::optional {header} : std::nullopt;
    };
    bool allow_complete_read = true;
    const auto content = [&](const std::string &path) -> std::optional<std::string> {
      if (!confined(path) || !allow_complete_read) {
        return std::nullopt;
      }
      return std::string(header.begin(), header.end());
    };

    EXPECT_TRUE(proc::catalog::read_configured_image("remote-session/remote-input.png", assets, read_header, content));
    EXPECT_TRUE(proc::catalog::read_configured_image(covers + "/game.png", assets, read_header, content));
    EXPECT_FALSE(proc::catalog::read_configured_image("../../outside.png", assets, read_header, content));
    EXPECT_FALSE(proc::catalog::read_configured_image((root / "custom.png").string(), assets, read_header, content));
    allow_complete_read = false;
    EXPECT_FALSE(proc::catalog::read_configured_image("cover.png", assets, read_header, content));
  }

  TEST(ProcessArtwork, PreviewVersionUsesValidatedParsedPathAndCurrentStamp) {
    const std::string assets = "virtual-assets";
    const auto path = proc::catalog::asset_path(assets, "cover.png");
    fake_images_t images {{{path, png()}}};
    const auto read = [&](const std::string &p) { return images.read(p); };
    std::string stamp = "100-9";
    int stamps = 0;
    const auto stat = [&](const std::string &p) -> std::optional<std::string> {
      EXPECT_EQ(p, path);
      ++stamps;
      return stamp;
    };
    const auto first = proc::catalog::configured_image_version("cover.png", assets, "art-a", read, stat);
    EXPECT_EQ(stamps, 1);
    stamp = "200-9";
    EXPECT_NE(first, proc::catalog::configured_image_version("cover.png", assets, "art-a", read, stat));
    EXPECT_NE(first, proc::catalog::configured_image_version("cover.png", assets, "art-b", read, stat));
    const auto raw = proc::catalog::configured_image_version("$(COVER)", assets, "art-a", read, stat);
    EXPECT_NE(first, raw);
    EXPECT_EQ(stamps, 3); // Unresolved saved JSON does not drive a filesystem stamp.
  }

  TEST(ProcessArtwork, PreviewVersionDoesNotStatUnvalidatedPaths) {
    const auto read = [](const std::string &) -> std::optional<proc::catalog::byte_buffer_t> { return std::nullopt; };
    const auto stat = [](const std::string &) -> std::optional<std::string> {
      ADD_FAILURE() << "Rejected paths must not reach the metadata reader";
      return "unexpected";
    };
    const auto version = proc::catalog::configured_image_version("outside.png", "assets", "art-a", read, stat);
    EXPECT_TRUE(version.ends_with("-unavailable"));
  }

  TEST(ProcessCatalog, ResolverPrefersUuidAndRejectsAmbiguousAliases) {
    const std::vector<app_identity_t> apps {
      {"uuid-a", "101", {"999"}},
      {"uuid-b", "202", {"999"}}
    };
    EXPECT_EQ(proc::catalog::resolve_app(apps, "101"), 0u);
    EXPECT_EQ(proc::catalog::resolve_app(apps, "bad", "uuid-b"), 1u);
    EXPECT_FALSE(proc::catalog::resolve_app(apps, "999").has_value());
    EXPECT_FALSE(proc::catalog::resolve_app(apps, "0").has_value());
  }
}  // namespace
