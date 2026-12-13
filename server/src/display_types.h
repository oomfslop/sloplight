/**
 * @file src/display_types.h
 * @brief Display device types, as libdisplaydevice defined them.
 */
#pragma once

#include <cstdint>
#include <optional>
#include <string>
#include <variant>
#include <vector>

namespace display_device {
  enum class HdrState {
    Disabled,
    Enabled
  };

  struct Resolution {
    unsigned int m_width {};
    unsigned int m_height {};

    friend bool operator==(const Resolution &, const Resolution &) = default;
  };

  struct Point {
    int m_x {};
    int m_y {};

    friend bool operator==(const Point &, const Point &) = default;
  };

  struct Rational {
    unsigned int m_numerator {};
    unsigned int m_denominator {};

    friend bool operator==(const Rational &, const Rational &) = default;
  };

  using FloatingPoint = std::variant<double, Rational>;

  struct EdidData {
    std::string m_manufacturer_id {};
    std::string m_product_code {};
    std::uint32_t m_serial_number {};
  };

  struct EnumeratedDevice {
    /// Only for active displays
    struct Info {
      Resolution m_resolution {};
      FloatingPoint m_resolution_scale {};
      FloatingPoint m_refresh_rate {};
      bool m_primary {};
      Point m_origin_point {};
      std::optional<HdrState> m_hdr_state {};
    };

    std::string m_device_id {};
    std::string m_monitor_device_path {};
    std::string m_display_name {};
    std::string m_friendly_name {};
    std::optional<EdidData> m_edid {};
    std::optional<Info> m_info {};
    std::vector<Rational> m_supported_refresh_rates {};
  };

  using EnumeratedDeviceList = std::vector<EnumeratedDevice>;

  enum class DeviceEnumerationDetail {
    Minimal,
    Full
  };

  struct SingleDisplayConfiguration {
    enum class DevicePreparation {
      VerifyOnly,
      EnsureActive,
      EnsurePrimary,
      EnsureOnlyDisplay
    };

    /// Empty for the primary display
    std::string m_device_id {};
    DevicePreparation m_device_prep {};
    std::optional<Resolution> m_resolution {};
    std::optional<FloatingPoint> m_refresh_rate {};
    std::optional<HdrState> m_hdr_state {};
  };
}  // namespace display_device
