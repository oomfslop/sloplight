#include "src/platform/windows/virtual_display.h"
#include "src/virtual_display_scale.h"

#include <atomic>
#include <cstring>

namespace VDISPLAY {
  namespace {
    std::atomic<int> client_scale_percent {0};
  }

  void set_client_scale_percent(const int percent) {
    client_scale_percent.store(percent);
  }

  std::uint32_t effective_virtual_display_scale_percent(
    const int configured_scale_percent,
    const std::uint32_t width,
    const std::uint32_t height
  ) {
    if (const auto client = client_scale_percent.load(); client > 0) {
      return static_cast<std::uint32_t>(client);
    }
    return virtual_display_scale::effective_percent(configured_scale_percent, width, height);
  }

  uuid_util::uuid_t virtualDisplayUuidFromStableId(const std::string &stable_id) {
    if (!stable_id.empty()) {
      try {
        return uuid_util::uuid_t::parse(stable_id);
      } catch (...) {
      }
    }

    uuid_util::uuid_t uuid {};
    constexpr std::uint64_t k_fnv_offset = 14695981039346656037ull;
    constexpr std::uint64_t k_fnv_prime = 1099511628211ull;

    const auto hash_with_domain = [&](const std::string_view domain) {
      std::uint64_t hash = k_fnv_offset;
      for (const auto ch : domain) {
        hash ^= static_cast<std::uint8_t>(ch);
        hash *= k_fnv_prime;
      }
      for (const auto ch : stable_id) {
        hash ^= static_cast<std::uint8_t>(ch);
        hash *= k_fnv_prime;
      }
      return hash;
    };

    uuid.b64[0] = hash_with_domain("sunshine-virtual-display-a:");
    uuid.b64[1] = hash_with_domain("sunshine-virtual-display-b:");
    uuid.b8[6] = static_cast<std::uint8_t>((uuid.b8[6] & 0x0f) | 0x50);
    uuid.b8[8] = static_cast<std::uint8_t>((uuid.b8[8] & 0x3f) | 0x80);
    if (uuid.b64[0] == 0 && uuid.b64[1] == 0) {
      uuid.b8[15] = 1;
    }
    return uuid;
  }

  uuid_util::uuid_t persistentVirtualDisplayUuid() {
    // The shared encoder-probe display needs a stable identity that cannot be
    // inherited from a paired client's persisted state.
    return virtualDisplayUuidFromStableId(std::string {policy::ensure_display_stable_id});
  }

  GUID sharedVirtualDisplayGuid() {
    const auto uuid = persistentVirtualDisplayUuid();
    GUID guid {};
    std::memcpy(&guid, uuid.b8, sizeof(guid));
    return guid;
  }
}  // namespace VDISPLAY
