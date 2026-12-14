/**
 * @file src/display_device.cpp
 * @brief Definitions for display device handling.
 */
// header include
#include "display_device.h"

// lib includes
#include <boost/algorithm/string.hpp>
#include <nlohmann/json.hpp>

// local includes
#include "platform/common.h"

#ifdef _WIN32
  #include "platform/windows/misc.h"
  #include "rust.h"
#endif

namespace display_device {
  namespace {
    const char *to_string(HdrState state) {
      return state == HdrState::Enabled ? "Enabled" : "Disabled";
    }

    HdrState parse_hdr_state(const nlohmann::json &json) {
      if (json == "Enabled") return HdrState::Enabled;
      if (json == "Disabled") return HdrState::Disabled;
      throw std::runtime_error("HdrState is missing enum mapping!");
    }

    nlohmann::json to_json(const Rational &value) {
      return {{"numerator", value.m_numerator}, {"denominator", value.m_denominator}};
    }

    Rational parse_rational(const nlohmann::json &json) {
      return {json.at("numerator").get<unsigned int>(), json.at("denominator").get<unsigned int>()};
    }

    nlohmann::json to_json(const FloatingPoint &value) {
      if (const auto *rational = std::get_if<Rational>(&value)) {
        return {{"type", "rational"}, {"value", to_json(*rational)}};
      }
      return {{"type", "double"}, {"value", std::get<double>(value)}};
    }

    FloatingPoint parse_floating_point(const nlohmann::json &json) {
      const auto type = json.at("type").get<std::string>();
      if (type == "double") return json.at("value").get<double>();
      if (type == "rational") return parse_rational(json.at("value"));
      throw std::runtime_error("Could not parse variant from type " + type + "!");
    }

    nlohmann::json to_json(const std::optional<HdrState> &state) {
      return state ? nlohmann::json(to_string(*state)) : nlohmann::json(nullptr);
    }

    std::optional<HdrState> parse_optional_hdr_state(const nlohmann::json &json) {
      return json.is_null() ? std::nullopt : std::optional {parse_hdr_state(json)};
    }
  }  // namespace

  void to_json(nlohmann::json &json, const Point &point) {
    json = {{"x", point.m_x}, {"y", point.m_y}};
  }

  void to_json(nlohmann::json &json, const EnumeratedDevice &device) {
    json = {
      {"device_id", device.m_device_id},
      {"monitor_device_path", device.m_monitor_device_path},
      {"display_name", device.m_display_name},
      {"friendly_name", device.m_friendly_name},
      {"edid", nullptr},
      {"info", nullptr},
      {"supported_refresh_rates", nlohmann::json::array()},
    };
    if (device.m_edid) {
      json["edid"] = {
        {"manufacturer_id", device.m_edid->m_manufacturer_id},
        {"product_code", device.m_edid->m_product_code},
        {"serial_number", device.m_edid->m_serial_number},
      };
    }
    if (const auto &info = device.m_info) {
      json["info"] = {
        {"resolution", {{"width", info->m_resolution.m_width}, {"height", info->m_resolution.m_height}}},
        {"resolution_scale", to_json(info->m_resolution_scale)},
        {"refresh_rate", to_json(info->m_refresh_rate)},
        {"primary", info->m_primary},
        {"origin_point", info->m_origin_point},
        {"hdr_state", to_json(info->m_hdr_state)},
      };
    }
    for (const auto &rate : device.m_supported_refresh_rates) {
      json["supported_refresh_rates"].push_back(to_json(rate));
    }
  }

  void from_json(const nlohmann::json &json, EnumeratedDevice &device) {
    device.m_device_id = json.at("device_id").get<std::string>();
    device.m_monitor_device_path = json.at("monitor_device_path").get<std::string>();
    device.m_display_name = json.at("display_name").get<std::string>();
    device.m_friendly_name = json.at("friendly_name").get<std::string>();
    device.m_edid.reset();
    if (const auto &edid = json.at("edid"); !edid.is_null()) {
      device.m_edid = EdidData {
        edid.at("manufacturer_id").get<std::string>(),
        edid.at("product_code").get<std::string>(),
        edid.at("serial_number").get<std::uint32_t>(),
      };
    }
    device.m_info.reset();
    if (const auto &info = json.at("info"); !info.is_null()) {
      const auto &resolution = info.at("resolution");
      const auto &origin = info.at("origin_point");
      device.m_info = EnumeratedDevice::Info {
        .m_resolution = {resolution.at("width").get<unsigned int>(), resolution.at("height").get<unsigned int>()},
        .m_resolution_scale = parse_floating_point(info.at("resolution_scale")),
        .m_refresh_rate = parse_floating_point(info.at("refresh_rate")),
        .m_primary = info.at("primary").get<bool>(),
        .m_origin_point = {origin.at("x").get<int>(), origin.at("y").get<int>()},
        .m_hdr_state = parse_optional_hdr_state(info.at("hdr_state")),
      };
    }
    device.m_supported_refresh_rates.clear();
    for (const auto &rate : json.at("supported_refresh_rates")) {
      device.m_supported_refresh_rates.push_back(parse_rational(rate));
    }
  }

#ifdef _WIN32
  std::optional<EnumeratedDeviceList> enum_available_devices(DeviceEnumerationDetail detail, bool skip_recovery) {
    std::string json;
    if (!rust_display_enumerate(detail == DeviceEnumerationDetail::Full, skip_recovery, &json, rust_write_string)) {
      return std::nullopt;
    }
    return nlohmann::json::parse(json).get<EnumeratedDeviceList>();
  }
#endif

  // Old in-process API removed: no init/apply/revert/enumeration here.

  std::optional<std::string> active_display_name_for_device_id(const std::string &device_id) {
#ifdef _WIN32
    if (!device_id.empty()) {
      try {
        std::string display_name;
        if (rust_display_get_display_name(device_id.c_str(), &display_name, rust_write_string)) {
          return display_name;
        }
      } catch (...) {
        // A missing or unqueryable exact device cannot establish capture readiness.
      }
    }
#else
    (void) device_id;
#endif
    return std::nullopt;
  }

  std::string map_output_name(const std::string &output_name) {
#ifdef _WIN32
    try {
      if (output_name.empty()) {
        return output_name;
      }

      // If caller already provided a Windows logical display name, return it.
      // These are of the form "\\.\\DISPLAY#".
      const auto is_win_display_name = [&]() -> bool {
        // Minimal check: begins with \\.\DISPLAY (case-insensitive)
        static const std::string prefix = "\\\\.\\DISPLAY";
        if (output_name.size() < prefix.size()) {
          return false;
        }
        for (size_t i = 0; i < prefix.size(); ++i) {
          if (std::tolower((unsigned char) output_name[i]) != std::tolower((unsigned char) prefix[i])) {
            return false;
          }
        }
        return true;
      }();
      if (is_win_display_name) {
        return output_name;
      }

      // Otherwise try to map any provided identifier (device_id, friendly name, or display name)
      // to the Windows logical display name using the display device enumeration.
      const auto devices = enum_available_devices(DeviceEnumerationDetail::Minimal).value_or(EnumeratedDeviceList {});

      auto equals_ci = [](const std::string &a, const std::string &b) {
        if (a.size() != b.size()) {
          return false;
        }
        for (size_t i = 0; i < a.size(); ++i) {
          if (std::tolower((unsigned char) a[i]) != std::tolower((unsigned char) b[i])) {
            return false;
          }
        }
        return true;
      };

      for (const auto &d : devices) {
        // Match against device_id (preferred), display_name, or friendly_name
        if ((!d.m_device_id.empty() && equals_ci(d.m_device_id, output_name)) ||
            (!d.m_display_name.empty() && equals_ci(d.m_display_name, output_name)) ||
            (!d.m_friendly_name.empty() && equals_ci(d.m_friendly_name, output_name))) {
          if (!d.m_display_name.empty()) {
            return d.m_display_name;  // Return logical name consumable by DXGI
          }
          break;
        }
      }

      // Fallback to original if not found
      return output_name;
    } catch (...) {
      // If enumeration fails for any reason, fall back to the provided value.
      return output_name;
    }
#else
    // Non-Windows: no mapping needed
    return output_name;
#endif
  }

  output_state_e get_output_state(const std::string &output_name) {
#ifdef _WIN32
    try {
      // Enumeration returns an empty list when QueryDisplayConfig fails.
      // Observe that query in the same enumeration so a transient failure is
      // not mistaken for a missing selection and replaced with a new VDD.
      const auto devices = enum_available_devices(DeviceEnumerationDetail::Minimal, true);
      if (!devices) {
        return output_state_e::unknown;
      }

      const auto active_state = [](const EnumeratedDevice &device) {
        return platf::configured_capture_adapter_has_output({device.m_display_name}) ?
                 output_state_e::active : output_state_e::adapter_mismatch;
      };
      for (const auto &device : *devices) {
        if (output_name.empty()) {
          if (!device.m_display_name.empty() && device.m_info && device.m_info->m_primary) {
            return active_state(device);
          }
        } else if ((!device.m_device_id.empty() && boost::iequals(device.m_device_id, output_name)) ||
                   (!device.m_display_name.empty() && boost::iequals(device.m_display_name, output_name)) ||
                   (!device.m_friendly_name.empty() && boost::iequals(device.m_friendly_name, output_name))) {
          return device.m_display_name.empty() ? output_state_e::inactive : active_state(device);
        }
      }
      return output_state_e::missing;
    } catch (...) {
      return output_state_e::unknown;
    }
#else
    (void) output_name;
    return output_state_e::unknown;
#endif
  }

  bool output_exists(const std::string &output_name) {
#ifdef _WIN32
    if (output_name.empty()) {
      return true;
    }

    try {
      const auto devices = enum_available_devices(DeviceEnumerationDetail::Minimal).value_or(EnumeratedDeviceList {});

      auto equals_ci = [](const std::string &a, const std::string &b) {
        if (a.size() != b.size()) {
          return false;
        }
        for (size_t i = 0; i < a.size(); ++i) {
          if (std::tolower((unsigned char) a[i]) != std::tolower((unsigned char) b[i])) {
            return false;
          }
        }
        return true;
      };

      for (const auto &d : devices) {
        if ((!d.m_device_id.empty() && equals_ci(d.m_device_id, output_name)) ||
            (!d.m_display_name.empty() && equals_ci(d.m_display_name, output_name)) ||
            (!d.m_friendly_name.empty() && equals_ci(d.m_friendly_name, output_name))) {
          return true;
        }
      }

      return false;
    } catch (...) {
      // Avoid false negatives if enumeration fails; assume the display may exist.
      return true;
    }
#else
    (void) output_name;
    return true;
#endif
  }

  bool output_is_active(const std::string &output_name) {
#ifdef _WIN32
    if (output_name.empty()) {
      return true;
    }

    try {
      const auto devices = enum_available_devices(DeviceEnumerationDetail::Minimal).value_or(EnumeratedDeviceList {});

      auto equals_ci = [](const std::string &a, const std::string &b) {
        if (a.size() != b.size()) {
          return false;
        }
        for (size_t i = 0; i < a.size(); ++i) {
          if (std::tolower((unsigned char) a[i]) != std::tolower((unsigned char) b[i])) {
            return false;
          }
        }
        return true;
      };

      for (const auto &d : devices) {
        if ((!d.m_device_id.empty() && equals_ci(d.m_device_id, output_name)) ||
            (!d.m_display_name.empty() && equals_ci(d.m_display_name, output_name)) ||
            (!d.m_friendly_name.empty() && equals_ci(d.m_friendly_name, output_name))) {
          return !d.m_display_name.empty();
        }
      }

      return false;
    } catch (...) {
      // Avoid false negatives if enumeration fails; assume the display may be active.
      return true;
    }
#else
    (void) output_name;
    return true;
#endif
  }

}  // namespace display_device
