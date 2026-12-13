#include "src/platform/windows/display_helper_borrow_native.h"
#include "virtual_display.h"

#include "src/config.h"
#include "src/display_device.h"
#include "src/logging.h"
#include "src/platform/windows/display_helper_coordinator.h"
#include "src/platform/windows/misc.h"
#include "src/process.h"

#include <algorithm>
#include <array>
#include <iterator>
#include <mutex>
#include <utility>
#include <vector>

#include <boost/algorithm/string/predicate.hpp>

namespace VDISPLAY {
  HANDLE VIRTUAL_DISPLAY_DRIVER_HANDLE = INVALID_HANDLE_VALUE;
}

namespace VDISPLAY_SUNSHINE {
  std::optional<std::shared_ptr<void>> retain_borrow_native_resources();
  bool supportsRequestedResolutionCatalog();
  bool hasOwnedVirtualDisplays();
  bool allowsSharedCatalogCapture();
  std::optional<bool> virtualDisplayCatalogMatches(const GUID &guid, uint32_t width, uint32_t height, bool requested_only);
  using VDISPLAY::DRIVER_STATUS;
  using VDISPLAY::TrackedDisplayCleanupTarget;
  using VDISPLAY::VirtualDisplayCreationResult;
  using VDISPLAY::VirtualDisplayInfo;
  using VDISPLAY::VirtualDisplayRecoveryParams;
  using VDISPLAY::ensure_display_result;

  void closeVDisplayDevice();
  DRIVER_STATUS openVDisplayDevice();
  bool ensure_driver_is_ready();
  bool startPingThread(std::function<void()> failCb);
  void setWatchdogFeedingEnabled(bool enable);
  bool renderAdapterRequestProvenanceMatches(
    const GUID &guid,
    const LUID &requested_luid,
    std::string_view context
  );
  bool setRenderAdapterByLuid(const LUID &adapter_luid, const std::wstring &adapter_name, std::uint64_t dedicated_video_memory, std::uint64_t shared_system_memory);
  bool setRenderAdapterByName(const std::wstring &adapterName);
  bool setRenderAdapterWithMostDedicatedMemory();
  void ensureVirtualDisplayRegistryDefaults();
  std::optional<VirtualDisplayCreationResult> createVirtualDisplay(
    const char *s_client_uid,
    const char *s_client_name,
    const char *s_hdr_profile,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    const GUID &guid,
    uint32_t base_fps_millihz,
    bool framegen_refresh_active,
    int framegen_refresh_multiplier,
    std::optional<bool> hdr_requested,
    bool allow_pending_enumeration,
    bool replace_existing,
    bool preserve_peer_displays,
    bool requested_resolution_only
  );
  void applyHdrProfileToOutput(const char *s_client_name, const char *s_hdr_profile, const char *s_device_id);
  void restorePhysicalHdrProfiles();
  bool removeVirtualDisplay(const GUID &guid);
  bool removeAllVirtualDisplays();
  void schedule_virtual_display_recovery_monitor(const VirtualDisplayRecoveryParams &params);
  void cancel_virtual_display_recovery_monitor(const GUID &guid);
  void cancel_all_virtual_display_recovery_monitors();
  void request_virtual_display_recovery_shutdown();
  void join_virtual_display_recovery_monitors();
  bool is_virtual_display_guid_tracked(const GUID &guid);
  std::vector<TrackedDisplayCleanupTarget> tracked_display_cleanup_targets();
  bool tracked_display_cleanup_target_matches(
    const std::array<std::uint8_t, 16> &guid_bytes,
    const std::string &device_id);
  bool remove_tracked_display_cleanup_target(const TrackedDisplayCleanupTarget &target);
  std::optional<bool> classify_virtual_display_output(const std::string &output_identifier);
  std::optional<std::string> resolveVirtualDisplayDeviceId(const std::wstring &display_name);
  std::optional<std::string> resolveVirtualDisplayDeviceIdForClient(const std::string &client_name);
  std::optional<std::string> resolveActiveVirtualDisplayDeviceId(const std::string &preferred_output_identifier, const std::string &client_name, bool allow_any_fallback);
  std::optional<std::string> resolveActiveVirtualDisplayDeviceIdForStableId(
    const std::string &stable_id,
    const std::string &preferred_output_identifier,
    const std::string &client_name,
    bool allow_any_fallback
  );
  std::optional<std::string> resolveAnyVirtualDisplayDeviceId();
  bool is_virtual_display_output(const std::string &output_identifier);
  bool driver_supports_frame_push_capture();
  std::optional<VDISPLAY::FramePushTarget> frame_push_target_for_output(const std::string &output_identifier);
  bool is_virtual_display_selection(const std::string &output_identifier);
  uint64_t client_uuid_to_virtual_display_id(const GUID &client_guid);
  uuid_util::uuid_t virtualDisplayUuidFromStableId(const std::string &stable_id);
  GUID sharedVirtualDisplayGuid();
  bool is_sunshine_virtual_display_identity(const std::string &device_path, const std::string &friendly_name, const std::string &edid_manufacturer_id, const std::string &edid_product_code);
  bool isVirtualDisplayDriverInstalled();
  std::vector<VirtualDisplayInfo> enumerateVirtualDisplays();
  uuid_util::uuid_t persistentVirtualDisplayUuid();
  bool has_active_physical_display();
  bool should_auto_enable_virtual_display();
  ensure_display_result ensure_display(const std::optional<LUID> &required_adapter_luid);
  void cleanup_ensure_display(const ensure_display_result &result);
  bool has_retained_ensure_display();
  void cleanup_retained_ensure_display();
}  // namespace VDISPLAY_SUNSHINE

namespace VDISPLAY_SUDOVDA {
  std::optional<std::shared_ptr<void>> retain_borrow_native_resources();
  using VDISPLAY::DRIVER_STATUS;
  using VDISPLAY::VirtualDisplayCreationResult;
  using VDISPLAY::VirtualDisplayInfo;
  using VDISPLAY::VirtualDisplayRecoveryParams;
  using VDISPLAY::ensure_display_result;
  using VDISPLAY::TrackedDisplayCleanupTarget;

  void closeVDisplayDevice();
  DRIVER_STATUS openVDisplayDevice();
  bool ensure_driver_is_ready();
  bool startPingThread(std::function<void()> failCb);
  void setWatchdogFeedingEnabled(bool enable);
  bool renderAdapterRequestProvenanceMatches(
    const GUID &guid,
    const LUID &requested_luid,
    std::string_view context
  );
  bool setRenderAdapterByLuid(const LUID &adapter_luid, const std::wstring &adapter_name, std::uint64_t dedicated_video_memory, std::uint64_t shared_system_memory);
  bool setRenderAdapterByName(const std::wstring &adapterName);
  bool setRenderAdapterWithMostDedicatedMemory();
  void ensureVirtualDisplayRegistryDefaults();
  std::optional<VirtualDisplayCreationResult> createVirtualDisplay(
    const char *s_client_uid,
    const char *s_client_name,
    const char *s_hdr_profile,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    const GUID &guid,
    uint32_t base_fps_millihz,
    bool framegen_refresh_active,
    int framegen_refresh_multiplier,
    std::optional<bool> hdr_requested,
    bool allow_pending_enumeration,
    bool replace_existing,
    bool preserve_peer_displays
  );
  void applyHdrProfileToOutput(const char *s_client_name, const char *s_hdr_profile, const char *s_device_id);
  void restorePhysicalHdrProfiles();
  bool removeVirtualDisplay(const GUID &guid);
  bool removeAllVirtualDisplays();
  void schedule_virtual_display_recovery_monitor(const VirtualDisplayRecoveryParams &params);
  void cancel_virtual_display_recovery_monitor(const GUID &guid);
  void cancel_all_virtual_display_recovery_monitors();
  void request_virtual_display_recovery_shutdown();
  void join_virtual_display_recovery_monitors();
  bool is_virtual_display_guid_tracked(const GUID &guid);
  std::vector<TrackedDisplayCleanupTarget> tracked_display_cleanup_targets();
  bool tracked_display_cleanup_target_matches(
    const std::array<std::uint8_t, 16> &guid_bytes,
    const std::string &device_id);
  bool remove_tracked_display_cleanup_target(const TrackedDisplayCleanupTarget &target);
  std::optional<bool> classify_virtual_display_output(const std::string &output_identifier);
  std::optional<std::string> resolveVirtualDisplayDeviceId(const std::wstring &display_name);
  std::optional<std::string> resolveVirtualDisplayDeviceIdForClient(const std::string &client_name);
  std::optional<std::string> resolveActiveVirtualDisplayDeviceId(const std::string &preferred_output_identifier, const std::string &client_name, bool allow_any_fallback);
  std::optional<std::string> resolveActiveVirtualDisplayDeviceIdForStableId(
    const std::string &stable_id,
    const std::string &preferred_output_identifier,
    const std::string &client_name,
    bool allow_any_fallback
  );
  std::optional<std::string> resolveAnyVirtualDisplayDeviceId();
  bool is_virtual_display_output(const std::string &output_identifier);
  bool is_virtual_display_selection(const std::string &output_identifier);
  uint64_t client_uuid_to_vdd_display_id(const GUID &client_guid);
  GUID sharedVirtualDisplayGuid();
  bool isSudaVDADriverInstalled();
  std::vector<VirtualDisplayInfo> enumerateSudaVDADisplays();
  uuid_util::uuid_t persistentVirtualDisplayUuid();
  bool has_active_physical_display();
  bool should_auto_enable_virtual_display();
  ensure_display_result ensure_display(const std::optional<LUID> &required_adapter_luid);
  void cleanup_ensure_display(const ensure_display_result &result);
  bool has_retained_ensure_display();
  void cleanup_retained_ensure_display();
}  // namespace VDISPLAY_SUDOVDA

namespace {
  // Set while this thread works on a desk's SudoVDA display: everything it
  // asks VDISPLAY (render adapter, removal...) goes to SudoVDA too
  thread_local bool t_sudovda_scope = false;

  struct sudovda_scope_t {
    bool before = t_sudovda_scope;
    sudovda_scope_t() {
      t_sudovda_scope = true;
    }
    ~sudovda_scope_t() {
      t_sudovda_scope = before;
    }
  };

  bool use_sunshine_driver() {
    return config::video.dd.use_sunshine_virtual_display_driver && !t_sudovda_scope;
  }
}  // namespace

namespace VDISPLAY {
  std::optional<std::shared_ptr<void>> retain_borrow_native_resources() {
    const auto sunshine = VDISPLAY_SUNSHINE::retain_borrow_native_resources();
    const auto sudovda = VDISPLAY_SUDOVDA::retain_borrow_native_resources();
    if (!sunshine || !sudovda) return std::nullopt;
    return std::static_pointer_cast<void>(std::make_shared<std::vector<std::shared_ptr<void>>>(
      std::initializer_list<std::shared_ptr<void>> {*sunshine, *sudovda}));
  }

  void closeVDisplayDevice() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    VDISPLAY_SUNSHINE::closeVDisplayDevice();
    VDISPLAY_SUDOVDA::closeVDisplayDevice();
  }

  DRIVER_STATUS openVDisplayDevice() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return DRIVER_STATUS::FAILED;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::openVDisplayDevice() : VDISPLAY_SUDOVDA::openVDisplayDevice();
  }

  bool ensure_driver_is_ready() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::ensure_driver_is_ready() : VDISPLAY_SUDOVDA::ensure_driver_is_ready();
  }

  bool startPingThread(std::function<void()> failCb) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::startPingThread(std::move(failCb)) : VDISPLAY_SUDOVDA::startPingThread(std::move(failCb));
  }

  void setWatchdogFeedingEnabled(bool enable) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    if (use_sunshine_driver()) {
      VDISPLAY_SUNSHINE::setWatchdogFeedingEnabled(enable);
    } else {
      VDISPLAY_SUDOVDA::setWatchdogFeedingEnabled(enable);
    }
  }

  bool setRenderAdapterByLuid(
    const LUID &adapter_luid,
    const std::wstring &adapter_name,
    const std::uint64_t dedicated_video_memory,
    const std::uint64_t shared_system_memory
  ) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ?
             VDISPLAY_SUNSHINE::setRenderAdapterByLuid(
               adapter_luid,
               adapter_name,
               dedicated_video_memory,
               shared_system_memory
             ) :
             VDISPLAY_SUDOVDA::setRenderAdapterByLuid(
               adapter_luid,
               adapter_name,
               dedicated_video_memory,
               shared_system_memory
             );
  }

  bool setRenderAdapterByName(const std::wstring &adapterName) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::setRenderAdapterByName(adapterName) : VDISPLAY_SUDOVDA::setRenderAdapterByName(adapterName);
  }

  bool setRenderAdapterWithMostDedicatedMemory() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::setRenderAdapterWithMostDedicatedMemory() : VDISPLAY_SUDOVDA::setRenderAdapterWithMostDedicatedMemory();
  }

  bool applyConfiguredRenderAdapterPreference(const std::string_view context) {
    const auto adapter = platf::resolve_preferred_render_adapter(
      config::video.adapter_name,
      config::video.adapter_pnp_id
    );
    if (!adapter) {
      BOOST_LOG(error)
        << "Virtual-display render-adapter preference could not be resolved for "
        << context << " (configured_name='" << config::video.adapter_name
        << "', configured_pnp_id='" << config::video.adapter_pnp_id
        << "', status=" << platf::adapter_resolution_status_name(adapter.status)
        << "). No fallback adapter will be used.";
      return false;
    }

    if (!setRenderAdapterByLuid(
          *adapter.luid,
          platf::from_utf8(adapter.description),
          adapter.dedicated_video_memory,
          adapter.shared_system_memory
        )) {
      BOOST_LOG(error)
        << "Virtual display rejected render-adapter request for '"
        << adapter.description << "'"
        << (adapter.pnp_id.empty() ? std::string {} : " (" + adapter.pnp_id + ")")
        << " during " << context << ". No fallback adapter will be used.";
      return false;
    }
    return true;
  }

  bool configuredRenderAdapterMatchesVirtualDisplay(
    const GUID &guid,
    const std::string_view context
  ) {
    const auto desired = platf::resolve_preferred_render_adapter(
      config::video.adapter_name,
      config::video.adapter_pnp_id
    );
    if (!desired) {
      BOOST_LOG(error)
        << "Cannot validate virtual-display render-adapter request provenance for "
        << context << " because the configured preference is unresolved (status="
        << platf::adapter_resolution_status_name(desired.status) << ").";
      return false;
    }
    return use_sunshine_driver() ?
             VDISPLAY_SUNSHINE::renderAdapterRequestProvenanceMatches(
               guid,
               *desired.luid,
               context
             ) :
             VDISPLAY_SUDOVDA::renderAdapterRequestProvenanceMatches(
               guid,
               *desired.luid,
               context
             );
  }

  void ensureVirtualDisplayRegistryDefaults() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    if (use_sunshine_driver()) {
      VDISPLAY_SUNSHINE::ensureVirtualDisplayRegistryDefaults();
    } else {
      VDISPLAY_SUDOVDA::ensureVirtualDisplayRegistryDefaults();
    }
  }

  std::optional<VirtualDisplayCreationResult> createVirtualDisplay(
    const char *s_client_uid,
    const char *s_client_name,
    const char *s_hdr_profile,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    const GUID &guid,
    uint32_t base_fps_millihz,
    bool framegen_refresh_active,
    int framegen_refresh_multiplier,
    std::optional<bool> hdr_requested,
    bool allow_pending_enumeration,
    bool replace_existing,
    bool preserve_peer_displays,
    bool requested_resolution_only
  ) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return {};
    if (use_sunshine_driver()) {
      return VDISPLAY_SUNSHINE::createVirtualDisplay(s_client_uid, s_client_name, s_hdr_profile, width, height, fps, guid, base_fps_millihz, framegen_refresh_active, framegen_refresh_multiplier, hdr_requested, allow_pending_enumeration, replace_existing, preserve_peer_displays, requested_resolution_only);
    }
    if (requested_resolution_only) return std::nullopt;
    return VDISPLAY_SUDOVDA::createVirtualDisplay(s_client_uid, s_client_name, s_hdr_profile, width, height, fps, guid, base_fps_millihz, framegen_refresh_active, framegen_refresh_multiplier, hdr_requested, allow_pending_enumeration, replace_existing, preserve_peer_displays);
  }

  bool hasOwnedSunshineVirtualDisplays() {
    return VDISPLAY_SUNSHINE::hasOwnedVirtualDisplays();
  }

  bool allowsSharedCatalogCapture() {
    // The current create-backend choice does not identify an existing capture.
    // Keep inspecting Sunshine until its last owned lease has been released.
    return (!use_sunshine_driver() && !hasOwnedSunshineVirtualDisplays()) ||
           VDISPLAY_SUNSHINE::allowsSharedCatalogCapture();
  }

  bool supportsRequestedResolutionCatalog() {
    return use_sunshine_driver() && VDISPLAY_SUNSHINE::supportsRequestedResolutionCatalog();
  }

  std::optional<bool> virtualDisplayCatalogMatches(const GUID &guid, uint32_t width, uint32_t height, bool requested_only) {
    if (!use_sunshine_driver() && !hasOwnedSunshineVirtualDisplays()) return requested_only ? std::optional<bool> {} : std::optional<bool> {true};
    return VDISPLAY_SUNSHINE::virtualDisplayCatalogMatches(guid, width, height, requested_only);
  }

  void applyHdrProfileToOutput(const char *s_client_name, const char *s_hdr_profile, const char *s_device_id) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    if (use_sunshine_driver()) {
      VDISPLAY_SUNSHINE::applyHdrProfileToOutput(s_client_name, s_hdr_profile, s_device_id);
    } else {
      VDISPLAY_SUDOVDA::applyHdrProfileToOutput(s_client_name, s_hdr_profile, s_device_id);
    }
  }

  void restorePhysicalHdrProfiles() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    VDISPLAY_SUNSHINE::restorePhysicalHdrProfiles();
    VDISPLAY_SUDOVDA::restorePhysicalHdrProfiles();
  }

  bool sudovdaReady() {
    sudovda_scope_t scope;
    static std::mutex mutex;
    static bool pinging = false;
    std::lock_guard lock(mutex);
    // The process-wide driver status is the streams' driver's: keep it
    const auto before = proc::vDisplayDriverStatusSnapshot();
    bool ok = VDISPLAY_SUDOVDA::openVDisplayDevice() == DRIVER_STATUS::OK;
    if (!ok && VDISPLAY_SUDOVDA::ensure_driver_is_ready()) ok = VDISPLAY_SUDOVDA::openVDisplayDevice() == DRIVER_STATUS::OK;
    if (ok && !pinging) {
      pinging = VDISPLAY_SUDOVDA::startPingThread([] {
        BOOST_LOG(warning) << "SudoVDA watchdog failed (app-window desks)";
      });
    }
    if (ok) VDISPLAY_SUDOVDA::setWatchdogFeedingEnabled(true);
    proc::setVDisplayDriverStatus(before.status, before.selection);
    return ok && pinging;
  }

  std::optional<VirtualDisplayCreationResult> createSudovdaDisplay(const char *s_client_uid, const char *s_client_name, uint32_t width, uint32_t height, uint32_t fps, const GUID &guid) {
    sudovda_scope_t scope;
    const auto before = proc::vDisplayDriverStatusSnapshot();
    auto result = VDISPLAY_SUDOVDA::createVirtualDisplay(s_client_uid, s_client_name, nullptr, width, height, fps, guid, 0, false, 1, std::nullopt, false, true, true);
    proc::setVDisplayDriverStatus(before.status, before.selection);
    return result;
  }

  bool removeSudovdaDisplay(const GUID &guid) {
    sudovda_scope_t scope;
    return VDISPLAY_SUDOVDA::removeVirtualDisplay(guid);
  }

  bool removeVirtualDisplay(const GUID &guid) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::removeVirtualDisplay(guid) : VDISPLAY_SUDOVDA::removeVirtualDisplay(guid);
  }

  namespace {
    std::mutex g_protected_mutex;
    std::vector<std::pair<GUID, std::wstring>> g_protected_displays;
  }  // namespace

  void set_virtual_display_protected(const GUID &guid, const std::wstring &device_name, bool protect) {
    std::lock_guard lock(g_protected_mutex);
    auto it = std::find_if(g_protected_displays.begin(), g_protected_displays.end(), [&](const auto &entry) {
      return IsEqualGUID(entry.first, guid);
    });
    if (protect && it == g_protected_displays.end()) g_protected_displays.emplace_back(guid, device_name);
    else if (protect) it->second = device_name;
    if (!protect && it != g_protected_displays.end()) g_protected_displays.erase(it);
  }

  bool is_virtual_display_protected(const GUID &guid) {
    std::lock_guard lock(g_protected_mutex);
    return std::any_of(g_protected_displays.begin(), g_protected_displays.end(), [&](const auto &entry) {
      return IsEqualGUID(entry.first, guid);
    });
  }

  bool is_virtual_display_protected(const std::wstring &device_name) {
    std::lock_guard lock(g_protected_mutex);
    return std::any_of(g_protected_displays.begin(), g_protected_displays.end(), [&](const auto &entry) {
      return !entry.second.empty() && _wcsicmp(entry.second.c_str(), device_name.c_str()) == 0;
    });
  }

  bool removeAllVirtualDisplays() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::removeAllVirtualDisplays() : VDISPLAY_SUDOVDA::removeAllVirtualDisplays();
  }

  void schedule_virtual_display_recovery_monitor(const VirtualDisplayRecoveryParams &params) {
    if (use_sunshine_driver()) {
      VDISPLAY_SUNSHINE::schedule_virtual_display_recovery_monitor(params);
    } else {
      VDISPLAY_SUDOVDA::schedule_virtual_display_recovery_monitor(params);
    }
  }

  void cancel_virtual_display_recovery_monitor(const GUID &guid) {
    // The display may have been created by either backend before a
    // configuration change, so cancel the matching identity in both.
    VDISPLAY_SUNSHINE::cancel_virtual_display_recovery_monitor(guid);
    VDISPLAY_SUDOVDA::cancel_virtual_display_recovery_monitor(guid);
  }

  void cancel_all_virtual_display_recovery_monitors() {
    // A retained display may have been created by either backend before a
    // configuration change. Cancellation is non-destructive and non-latching,
    // so cover both registries and allow the next session to arm fresh workers.
    VDISPLAY_SUNSHINE::cancel_all_virtual_display_recovery_monitors();
    VDISPLAY_SUDOVDA::cancel_all_virtual_display_recovery_monitors();
  }

  void request_virtual_display_recovery_shutdown() {
    VDISPLAY_SUNSHINE::request_virtual_display_recovery_shutdown();
    VDISPLAY_SUDOVDA::request_virtual_display_recovery_shutdown();
  }

  void join_virtual_display_recovery_monitors() {
    VDISPLAY_SUNSHINE::join_virtual_display_recovery_monitors();
    VDISPLAY_SUDOVDA::join_virtual_display_recovery_monitors();
  }

  bool is_virtual_display_guid_tracked(const GUID &guid) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::is_virtual_display_guid_tracked(guid) : VDISPLAY_SUDOVDA::is_virtual_display_guid_tracked(guid);
  }

  std::optional<std::string> resolveVirtualDisplayDeviceId(const std::wstring &display_name) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::resolveVirtualDisplayDeviceId(display_name) : VDISPLAY_SUDOVDA::resolveVirtualDisplayDeviceId(display_name);
  }

  std::optional<std::string> resolveVirtualDisplayDeviceIdForClient(const std::string &client_name) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::resolveVirtualDisplayDeviceIdForClient(client_name) : VDISPLAY_SUDOVDA::resolveVirtualDisplayDeviceIdForClient(client_name);
  }

  std::optional<std::string> resolveActiveVirtualDisplayDeviceId(const std::string &preferred_output_identifier, const std::string &client_name, bool allow_any_fallback) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::resolveActiveVirtualDisplayDeviceId(preferred_output_identifier, client_name, allow_any_fallback) : VDISPLAY_SUDOVDA::resolveActiveVirtualDisplayDeviceId(preferred_output_identifier, client_name, allow_any_fallback);
  }

  std::optional<std::string> resolveActiveVirtualDisplayDeviceIdForStableId(
    const std::string &stable_id,
    const std::string &preferred_output_identifier,
    const std::string &client_name,
    bool allow_any_fallback
  ) {
    if (use_sunshine_driver()) {
      return VDISPLAY_SUNSHINE::resolveActiveVirtualDisplayDeviceIdForStableId(stable_id, preferred_output_identifier, client_name, allow_any_fallback);
    }
    return VDISPLAY_SUDOVDA::resolveActiveVirtualDisplayDeviceIdForStableId(
      stable_id,
      preferred_output_identifier,
      client_name,
      allow_any_fallback
    );
  }

  std::optional<std::string> resolveAnyVirtualDisplayDeviceId() {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::resolveAnyVirtualDisplayDeviceId() : VDISPLAY_SUDOVDA::resolveAnyVirtualDisplayDeviceId();
  }

  bool is_virtual_display_output(const std::string &output_identifier) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::is_virtual_display_output(output_identifier) : VDISPLAY_SUDOVDA::is_virtual_display_output(output_identifier);
  }

  bool is_sunshine_virtual_display_output(const std::string &output_identifier) {
    return VDISPLAY_SUNSHINE::is_virtual_display_output(output_identifier);
  }

  bool driver_supports_frame_push_capture() {
    return VDISPLAY_SUNSHINE::driver_supports_frame_push_capture();
  }

  std::optional<FramePushTarget> frame_push_target_for_output(const std::string &output_identifier) {
    if (!use_sunshine_driver()) return std::nullopt;
    return VDISPLAY_SUNSHINE::frame_push_target_for_output(output_identifier);
  }

  bool is_virtual_display_selection(const std::string &output_identifier) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::is_virtual_display_selection(output_identifier) : VDISPLAY_SUDOVDA::is_virtual_display_selection(output_identifier);
  }

  std::vector<std::wstring> matchDisplay(std::wstring sMatch) {
    const auto displays = enumerateVirtualDisplays();
    std::vector<std::wstring> matches;
    for (const auto &display : displays) {
      if (display.device_name.find(sMatch) != std::wstring::npos) {
        matches.push_back(display.device_name);
      } else if (display.friendly_name.find(sMatch) != std::wstring::npos) {
        matches.push_back(display.friendly_name);
      }
    }
    return matches;
  }

  bool isVirtualDisplayDriverInstalled() {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::isVirtualDisplayDriverInstalled() : VDISPLAY_SUDOVDA::isSudaVDADriverInstalled();
  }

  std::vector<VirtualDisplayInfo> enumerateVirtualDisplays() {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::enumerateVirtualDisplays() : VDISPLAY_SUDOVDA::enumerateSudaVDADisplays();
  }

  bool has_active_physical_display() {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::has_active_physical_display() : VDISPLAY_SUDOVDA::has_active_physical_display();
  }

  bool should_auto_enable_virtual_display() {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::should_auto_enable_virtual_display() : VDISPLAY_SUDOVDA::should_auto_enable_virtual_display();
  }

  ensure_display_result ensure_display(const std::optional<LUID> &required_adapter_luid) {
    const bool sunshine_backend = use_sunshine_driver();
    auto result = sunshine_backend ?
                    VDISPLAY_SUNSHINE::ensure_display(required_adapter_luid) :
                    VDISPLAY_SUDOVDA::ensure_display(required_adapter_luid);
    result.backend = sunshine_backend ?
                       ensure_display_backend_e::sunshine :
                       ensure_display_backend_e::sudovda;
    return result;
  }

  std::optional<std::string> resolveUsableDisplayName(const std::string &device_id) {
    if (device_id.empty()) {
      return std::nullopt;
    }

    const auto devices =
      platf::display_helper::Coordinator::instance().enumerate_devices(
        display_device::DeviceEnumerationDetail::Minimal
      );
    if (!devices) {
      return std::nullopt;
    }

    for (const auto &device : *devices) {
      if (device.m_device_id.empty() ||
          !boost::iequals(device.m_device_id, device_id)) {
        continue;
      }
      if (device.m_display_name.empty()) {
        return std::nullopt;
      }
      return device.m_display_name;
    }
    return std::nullopt;
  }

  void cleanup_ensure_display(const ensure_display_result &result) {
    switch (result.backend) {
      case ensure_display_backend_e::sunshine:
        VDISPLAY_SUNSHINE::cleanup_ensure_display(result);
        return;
      case ensure_display_backend_e::sudovda:
        VDISPLAY_SUDOVDA::cleanup_ensure_display(result);
        return;
      case ensure_display_backend_e::none:
        return;
    }
  }

  bool has_retained_ensure_display() {
    // A retained display can outlive a configuration switch between
    // backends. Query both ownership registries instead of assuming the
    // currently selected backend owns all retained state.
    return VDISPLAY_SUNSHINE::has_retained_ensure_display() ||
           VDISPLAY_SUDOVDA::has_retained_ensure_display();
  }

  std::vector<TrackedDisplayCleanupTarget> tracked_display_cleanup_targets() {
    auto result = VDISPLAY_SUNSHINE::tracked_display_cleanup_targets();
    auto sudovda = VDISPLAY_SUDOVDA::tracked_display_cleanup_targets();
    result.insert(result.end(), std::make_move_iterator(sudovda.begin()), std::make_move_iterator(sudovda.end()));
    return result;
  }

  bool tracked_display_cleanup_target_matches(const TrackedDisplayCleanupTarget &target) {
    switch (target.backend) {
      case ensure_display_backend_e::sunshine:
        return VDISPLAY_SUNSHINE::tracked_display_cleanup_target_matches(target.guid_bytes, target.device_id);
      case ensure_display_backend_e::sudovda:
        return VDISPLAY_SUDOVDA::tracked_display_cleanup_target_matches(target.guid_bytes, target.device_id);
      case ensure_display_backend_e::none:
        return false;
    }
    return false;
  }

  bool remove_tracked_display_cleanup_target(const TrackedDisplayCleanupTarget &target) {
    switch (target.backend) {
      case ensure_display_backend_e::sunshine:
        return VDISPLAY_SUNSHINE::remove_tracked_display_cleanup_target(target);
      case ensure_display_backend_e::sudovda:
        return VDISPLAY_SUDOVDA::remove_tracked_display_cleanup_target(target);
      case ensure_display_backend_e::none:
        return false;
    }
    return false;
  }

  std::optional<bool> is_any_managed_virtual_display_output(const std::string &output_identifier) {
    if (output_identifier.empty()) return std::nullopt;
    const auto tracked_targets = tracked_display_cleanup_targets();
    if (std::any_of(tracked_targets.begin(), tracked_targets.end(), [&](const auto &target) {
          return boost::iequals(target.device_id, output_identifier);
        })) {
      return true;
    }
    const auto sunshine = VDISPLAY_SUNSHINE::classify_virtual_display_output(output_identifier);
    const auto sudovda = VDISPLAY_SUDOVDA::classify_virtual_display_output(output_identifier);
    if ((sunshine && *sunshine) || (sudovda && *sudovda)) return true;
    if (!sunshine || !sudovda) return std::nullopt;
    return false;
  }

  void cleanup_retained_ensure_display() {
    // Each backend must remove the GUID it actually retained. Do not rebuild
    // a persistent identity here: driver-accepted state can diverge from the
    // deterministic probe UUID and may not be visible to Windows yet.
    VDISPLAY_SUNSHINE::cleanup_retained_ensure_display();
    VDISPLAY_SUDOVDA::cleanup_retained_ensure_display();
  }
}  // namespace VDISPLAY
