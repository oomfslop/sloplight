/**
 * @file src/platform/linux/hdr_policy.h
 * @brief Pure HDR capability and metadata policy for Linux private displays.
 */
#pragma once

#include <array>
#include <cstdint>

namespace platf::linux_hdr {

  struct chromaticity_t {
    std::uint16_t x;
    std::uint16_t y;

    constexpr bool operator==(const chromaticity_t &) const = default;
  };

  struct mastering_metadata_t {
    std::array<chromaticity_t, 3> display_primaries;
    chromaticity_t white_point;
    std::uint16_t max_display_luminance;
    std::uint16_t min_display_luminance;
    std::uint16_t max_content_light_level;
    std::uint16_t max_frame_average_light_level;
    std::uint16_t max_full_frame_luminance;
  };

  // These values mirror Vibeshine's private-display CTA EDID: an approximately
  // 1000-nit desired peak and approximately 590-nit full-frame luminance.
  inline constexpr mastering_metadata_t private_display_mastering_metadata {
    .display_primaries = {{{35400, 14600}, {8500, 39850}, {6550, 2300}}},
    .white_point = {15635, 16450},
    .max_display_luminance = 1000,
    .min_display_luminance = 1,
    .max_content_light_level = 0,
    .max_frame_average_light_level = 0,
    .max_full_frame_luminance = 590,
  };

  // PipeWire currently exposes the transfer characteristics but not the
  // physical monitor's mastering metadata. Preserve the historical generic
  // fallback for non-private sources instead of attributing Vibeshine's EDID
  // luminance contract to every HDR monitor.
  inline constexpr mastering_metadata_t generic_pipewire_mastering_metadata {
    .display_primaries = {{{35400, 14600}, {8500, 39850}, {6550, 2300}}},
    .white_point = {15635, 16450},
    .max_display_luminance = 4000,
    .min_display_luminance = 1,
    .max_content_light_level = 0,
    .max_frame_average_light_level = 0,
    .max_full_frame_luminance = 0,
  };

  [[nodiscard]] constexpr const mastering_metadata_t &pipewire_mastering_metadata(
    const bool private_display
  ) noexcept {
    return private_display ? private_display_mastering_metadata : generic_pipewire_mastering_metadata;
  }

  /** KMS capture supports HDR10/PQ, not traditional-gamma HDR or HLG. */
  [[nodiscard]] constexpr bool is_hdr10_eotf(const std::uint8_t eotf) noexcept {
    return eotf == 2;  // HDMI_EOTF_SMPTE_ST2084
  }

}  // namespace platf::linux_hdr
