#pragma once

#ifdef _WIN32
#include "src/display_target_lease.h"
#include "src/platform/common.h"
#include "src/rust.h"
#include "src/platform/windows/virtual_display.h"
#include "src/remote_session.h"
#include "src/uuid.h"
#include <array>

#include "src/display_device.h"

#include <algorithm>
#include <cmath>
#include <limits>
#include <type_traits>
#include <variant>

namespace platf::windows_borrow {
  namespace detail {
    inline std::optional<bool> observed_hdr(const display_device::EnumeratedDevice &device) {
      if (device.m_info && device.m_info->m_hdr_state)
        return *device.m_info->m_hdr_state == display_device::HdrState::Enabled;
      // The enumeration uses nullopt for both unsupported HDR and failed queries.
      // Positively establish unsupported SDR; never turn a query error into
      // a false HDR bit that could admit the wrong existing output mode.
      if (!rust_display_is_sdr_only(device.m_device_id.c_str())) return std::nullopt;
      return false;
    }

    inline bool exact_shared_owner(const std::string &device_id,const std::string &persisted_guid) {
      // The encoder-probe fallback and arbitrary per-client VDDs are not the
      // persisted shared-game owner. A malformed/missing identity never falls back.
      if(device_id.empty() || persisted_guid.size()!=36 || VDISPLAY::has_retained_ensure_display())return false;
      for(std::size_t i=0;i<persisted_guid.size();++i) {
        if(i==8||i==13||i==18||i==23){if(persisted_guid[i]!='-')return false;}
        else if(!((persisted_guid[i]>='0'&&persisted_guid[i]<='9') || (persisted_guid[i]>='a'&&persisted_guid[i]<='f') || (persisted_guid[i]>='A'&&persisted_guid[i]<='F')))return false;
      }
      std::array<std::uint8_t,16> expected{};
      try {const auto parsed=uuid_util::uuid_t::parse(persisted_guid);std::copy_n(parsed.b8,expected.size(),expected.begin());}catch(...){return false;}
      if(std::ranges::all_of(expected,[](auto value){return value==0;}))return false;
      const auto targets=VDISPLAY::tracked_display_cleanup_targets();unsigned matches=0;
      for(const auto &entry:targets) {
        if(entry.guid_bytes!=expected)continue;
        // One shared GUID cannot name two live devices/backends. Reject the
        // entire ambiguous owner instead of accepting either requested pair.
        if(entry.device_id!=device_id || entry.backend==VDISPLAY::ensure_display_backend_e::none ||
           !VDISPLAY::tracked_display_cleanup_target_matches(entry) || ++matches!=1)return false;
      }
      return matches==1;
    }

    inline std::optional<display_target::observation_t> read_existing_exact_target(const display_target::descriptor_t &target,const std::string &shared_guid_snapshot) {
      if (target.platform != display_target::platform_e::windows_device || target.exact_id.empty()) return std::nullopt;
      const auto devices = display_device::enum_available_devices(display_device::DeviceEnumerationDetail::Full, true).value_or(display_device::EnumeratedDeviceList {});
      const auto device = std::find_if(devices.begin(), devices.end(), [&](const auto &value) {
        return value.m_device_id == target.exact_id;
      });
      if (device == devices.end() || !device->m_info || device->m_display_name.empty()) return std::nullopt;
      const auto virtual_output = VDISPLAY::is_any_managed_virtual_display_output(target.exact_id);
      if (!virtual_output || *virtual_output != (target.kind == display_target::kind_e::shared_virtual)) return std::nullopt;
      if(target.kind==display_target::kind_e::shared_virtual && !exact_shared_owner(target.exact_id,shared_guid_snapshot))return std::nullopt;
      const auto hdr = observed_hdr(*device);
      if (!hdr) return std::nullopt;
      const auto hz = std::visit([](const auto &value) -> double {
        using value_t = std::decay_t<decltype(value)>;
        if constexpr (std::is_same_v<value_t, double>) return value;
        else return value.m_denominator ? static_cast<double>(value.m_numerator) / value.m_denominator : 0.0;
      }, device->m_info->m_refresh_rate);
      const auto millihz = hz * 1000.0;
      const auto width = device->m_info->m_resolution.m_width, height = device->m_info->m_resolution.m_height;
      if (!std::isfinite(millihz) || millihz < 1 || millihz > std::numeric_limits<std::uint32_t>::max() ||
          width == 0 || height == 0 || width > std::numeric_limits<int>::max() || height > std::numeric_limits<int>::max()) return std::nullopt;
      const auto outputs = platf::display_names(platf::mem_type_e::dxgi);
      const auto output = std::find_if(outputs.begin(), outputs.end(), [&](const auto &name) {
        return _stricmp(name.c_str(), device->m_display_name.c_str()) == 0;
      });
      if (output == outputs.end()) return std::nullopt;
      return display_target::observation_t {target,
        {static_cast<int>(width), static_cast<int>(height), static_cast<std::uint32_t>(std::llround(millihz)), *hdr},
        *output, {}};
    }

  }

  inline void register_exact_target_probe(std::function<std::string()> shared_guid_snapshot) {
    remote_session::register_exact_target_probe([shared_guid_snapshot = std::move(shared_guid_snapshot)](const display_target::descriptor_t &target) {
      struct context_t {
        const display_target::descriptor_t &target;
        const std::function<std::string()> &shared_guid_snapshot;
        std::optional<display_target::observation_t> observed;
      } context {target, shared_guid_snapshot};
      const auto hold = rust_display_borrow_observe(
        &context,
        [](void *value) {
          auto &context = *static_cast<context_t *>(value);
          context.observed = detail::read_existing_exact_target(context.target, context.shared_guid_snapshot());
          return context.observed.has_value();
        },
        [] {
          display_target::leases().fence_unknown_release();
        }
      );
      if (!hold) return std::optional<display_target::observation_t> {};
      context.observed->runtime_hold = std::shared_ptr<void>(const_cast<void *>(hold), [](void *hold) {
        rust_display_borrow_release(hold);
      });
      return context.observed;
    });
  }
}
#endif
