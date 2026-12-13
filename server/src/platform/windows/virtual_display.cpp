#include "src/platform/windows/display_helper_borrow_native.h"
#include "virtual_display.h"
#include "virtual_display_refresh_policy.h"

#include "src/config.h"
#include "src/display_device.h"
#include "src/logging.h"
#include "src/platform/windows/display_helper_coordinator.h"
#include "src/platform/windows/misc.h"
#include "src/process.h"

#include <algorithm>
#include <array>
#include <cstring>
#include <memory>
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

  using VDISPLAY::DRIVER_STATUS;
  using VDISPLAY::VirtualDisplayCreationResult;

  VirtualDisplayCreationResult to_creation_result(const rust_sudovda_display_t &display) {
    VirtualDisplayCreationResult result {};
    if (display.display_name) result.display_name = platf::from_utf8(display.display_name);
    if (display.device_id) result.device_id = display.device_id;
    if (display.client_name) result.client_name = display.client_name;
    if (display.monitor_device_path) result.monitor_device_path = platf::from_utf8(display.monitor_device_path);
    result.reused_existing = display.reused_existing;
    result.confirmed_active = true;
    result.ready_since = std::chrono::steady_clock::now();
    return result;
  }

  std::uint32_t get_creation_refresh(std::uint32_t fps, std::uint32_t base_fps_millihz, bool framegen_refresh_active, int framegen_refresh_multiplier, std::uint32_t height) {
    static const auto windows_build = platf::query_windows_version().build_number;
    return VDISPLAY::policy::resolve_creation_refresh(fps, base_fps_millihz, framegen_refresh_active ? framegen_refresh_multiplier : 1, height, windows_build).requested_millihz;
  }

  std::optional<VirtualDisplayCreationResult> create_sudovda_display(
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
    bool replace_existing,
    bool preserve_peer_displays
  ) {
    std::optional<VirtualDisplayCreationResult> result;
    rust_sudovda_create(
      s_client_uid, s_client_name, s_hdr_profile, width, height, fps,
      get_creation_refresh(fps, base_fps_millihz, framegen_refresh_active, framegen_refresh_multiplier, height),
      &guid, replace_existing, preserve_peer_displays, &result,
      [](void *context, const rust_sudovda_display_t *display) {
        *static_cast<std::optional<VirtualDisplayCreationResult> *>(context) = to_creation_result(*display);
      }
    );
    return result;
  }

  bool start_sudovda_watchdog(std::function<void()> failed) {
    return rust_sudovda_start_watchdog({
      new std::function<void()>(std::move(failed)),
      [](void *context) {
        try {
          if (auto &failed = *static_cast<std::function<void()> *>(context)) failed();
        } catch (const std::exception &err) {
          BOOST_LOG(error) << "SudoVDA watchdog failure callback threw: " << err.what();
        } catch (...) {
          BOOST_LOG(error) << "SudoVDA watchdog failure callback threw an unknown exception.";
        }
      },
      [](void *context) {
        delete static_cast<std::function<void()> *>(context);
      },
    });
  }

  void schedule_sudovda_recovery_monitor(const VDISPLAY::VirtualDisplayRecoveryParams &params) {
    struct context_t {
      std::function<bool()> should_abort;
      decltype(params.on_recovery_success) on_recovery_success;
    };
    const auto display_name = params.display_name ? std::optional {platf::to_utf8(*params.display_name)} : std::nullopt;
    const auto monitor_path = params.monitor_device_path ? std::optional {platf::to_utf8(*params.monitor_device_path)} : std::nullopt;
    const auto c_str = [](const auto &value) {
      return value ? value->c_str() : nullptr;
    };
    const rust_sudovda_recovery_t recovery {
      .guid = &params.guid,
      .width = params.width,
      .height = params.height,
      .fps = params.fps,
      .refresh_millihz = get_creation_refresh(params.fps, params.base_fps_millihz, params.framegen_refresh_active, params.framegen_refresh_multiplier, params.height),
      .client_uid = params.client_uid.c_str(),
      .client_name = params.client_name.c_str(),
      .hdr_profile = c_str(params.hdr_profile),
      .display_name = c_str(display_name),
      .device_id = c_str(params.device_id),
      .monitor_device_path = c_str(monitor_path),
      .max_attempts = params.max_attempts,
      .context = new context_t {params.should_abort, params.on_recovery_success},
      .should_abort = [](void *context) {
        const auto &should_abort = static_cast<context_t *>(context)->should_abort;
        return should_abort && should_abort();
      },
      .on_success = [](void *context, const rust_sudovda_display_t *display, rust_cancel_t cancel, const char *target, void **rollback) {
        *rollback = nullptr;
        const auto &on_success = static_cast<context_t *>(context)->on_recovery_success;
        if (!on_success) return true;
        try {
          if (auto publication = on_success(to_creation_result(*display), [cancel] { return cancel.cancelled && cancel.cancelled(cancel.context); })) {
            *rollback = new std::function<void()>(std::move(publication));
          }
          return true;
        } catch (const std::exception &e) {
          BOOST_LOG(error) << "Virtual display recovery callback failed for " << target << ": " << e.what();
        } catch (...) {
          BOOST_LOG(error) << "Virtual display recovery callback failed for " << target << '.';
        }
        return false;
      },
      .finish_rollback = [](void *rollback, bool run, const char *target) {
        const std::unique_ptr<std::function<void()>> publication(static_cast<std::function<void()> *>(rollback));
        if (!publication || !run) return;
        try {
          (*publication)();
        } catch (const std::exception &e) {
          BOOST_LOG(error) << "Virtual display recovery publication rollback failed for " << target << ": " << e.what();
        } catch (...) {
          BOOST_LOG(error) << "Virtual display recovery publication rollback failed for " << target << '.';
        }
      },
      .release = [](void *context) {
        delete static_cast<context_t *>(context);
      },
    };
    rust_sudovda_schedule_recovery(&recovery);
  }

  std::vector<std::string> get_sudovda_physical_names() {
    std::vector<std::string> names;
    rust_sudovda_get_physical_names(&names, [](void *context, const std::uint8_t *data, std::size_t length) {
      static_cast<std::vector<std::string> *>(context)->emplace_back(reinterpret_cast<const char *>(data), length);
    });
    return names;
  }

  bool sudovda_has_active_physical_display() {
    const auto names = get_sudovda_physical_names();
    if (names.empty()) {
      BOOST_LOG(debug) << "No active physical display found, returning false";
      return false;
    }
    return platf::configured_capture_adapter_has_output(names);
  }

  bool sudovda_should_auto_enable_virtual_display() {
    if (!rust_sudovda_is_installed()) {
      BOOST_LOG(warning) << "Suda VDA driver not installed, not enabling virtual display.";
      return false;
    }
    if (sudovda_has_active_physical_display()) {
      BOOST_LOG(debug) << "Active physical display detected, not enabling virtual display.";
      return false;
    }
    return true;
  }

  // Host-owned probe displays are disabled, so this never creates one
  VDISPLAY::ensure_display_result sudovda_ensure_display(const std::optional<LUID> &required_adapter_luid) {
    VDISPLAY::ensure_display_result result;
    const auto names = get_sudovda_physical_names();
    if (!names.empty()) {
      if (!required_adapter_luid || platf::adapter_drives_any_output(*required_adapter_luid, names) != platf::adapter_output_match_e::no_match) {
        result.readiness = VDISPLAY::ensure_display_readiness_e::existing_display;
      } else {
        BOOST_LOG(info)
          << "Encoder probe deferred: the requested adapter has no active physical output, and host-owned probe displays are disabled while a physical desktop exists.";
      }
      return result;
    }
    BOOST_LOG(info) << "Encoder probe deferred until a requesting client owns a usable display.";
    return result;
  }

  template<typename F>
  std::optional<std::string> read_sudovda_string(F &&read) {
    std::string value;
    if (!read(&value, rust_write_string)) return std::nullopt;
    return value;
  }
}  // namespace

namespace VDISPLAY {
  std::optional<std::shared_ptr<void>> retain_borrow_native_resources() {
    const auto sunshine = VDISPLAY_SUNSHINE::retain_borrow_native_resources();
    void *sudovda_handle = nullptr;
    if (!sunshine || !rust_sudovda_duplicate_handle(&sudovda_handle)) return std::nullopt;
    std::shared_ptr<void> sudovda;
    if (sudovda_handle) sudovda.reset(sudovda_handle, [](void *handle) { CloseHandle(static_cast<HANDLE>(handle)); });
    return std::static_pointer_cast<void>(std::make_shared<std::vector<std::shared_ptr<void>>>(
      std::initializer_list<std::shared_ptr<void>> {*sunshine, sudovda}));
  }

  void closeVDisplayDevice() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    VDISPLAY_SUNSHINE::closeVDisplayDevice();
    rust_sudovda_close();
  }

  DRIVER_STATUS openVDisplayDevice() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return DRIVER_STATUS::FAILED;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::openVDisplayDevice() : static_cast<DRIVER_STATUS>(rust_sudovda_open());
  }

  bool ensure_driver_is_ready() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::ensure_driver_is_ready() : rust_sudovda_ensure_ready();
  }

  bool startPingThread(std::function<void()> failCb) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::startPingThread(std::move(failCb)) : start_sudovda_watchdog(std::move(failCb));
  }

  void setWatchdogFeedingEnabled(bool enable) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    if (use_sunshine_driver()) {
      VDISPLAY_SUNSHINE::setWatchdogFeedingEnabled(enable);
    } else {
      rust_sudovda_set_feeding(enable);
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
             rust_sudovda_set_render_adapter(
               &adapter_luid,
               adapter_name.c_str(),
               dedicated_video_memory,
               shared_system_memory
             );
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
             rust_sudovda_render_adapter_matches(
               &guid,
               &*desired.luid,
               std::string(context).c_str()
             );
  }

  void ensureVirtualDisplayRegistryDefaults() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    if (use_sunshine_driver()) {
      VDISPLAY_SUNSHINE::ensureVirtualDisplayRegistryDefaults();
    } else {
      rust_sudovda_set_registry_defaults();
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
    return create_sudovda_display(s_client_uid, s_client_name, s_hdr_profile, width, height, fps, guid, base_fps_millihz, framegen_refresh_active, framegen_refresh_multiplier, replace_existing, preserve_peer_displays);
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
      rust_sudovda_apply_hdr_profile(s_client_name, s_hdr_profile, s_device_id);
    }
  }

  void restorePhysicalHdrProfiles() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    VDISPLAY_SUNSHINE::restorePhysicalHdrProfiles();
    rust_sudovda_restore_hdr_profiles();
  }

  bool sudovdaReady() {
    sudovda_scope_t scope;
    static std::mutex mutex;
    static bool pinging = false;
    std::lock_guard lock(mutex);
    // The process-wide driver status is the streams' driver's: keep it
    const auto before = proc::vDisplayDriverStatusSnapshot();
    bool ok = rust_sudovda_open() == static_cast<int>(DRIVER_STATUS::OK);
    if (!ok && rust_sudovda_ensure_ready()) ok = rust_sudovda_open() == static_cast<int>(DRIVER_STATUS::OK);
    if (ok && !pinging) {
      pinging = start_sudovda_watchdog([] {
        BOOST_LOG(warning) << "SudoVDA watchdog failed (app-window desks)";
      });
    }
    if (ok) rust_sudovda_set_feeding(true);
    proc::setVDisplayDriverStatus(before.status, before.selection);
    return ok && pinging;
  }

  std::optional<VirtualDisplayCreationResult> createSudovdaDisplay(const char *s_client_uid, const char *s_client_name, uint32_t width, uint32_t height, uint32_t fps, const GUID &guid) {
    sudovda_scope_t scope;
    const auto before = proc::vDisplayDriverStatusSnapshot();
    auto result = create_sudovda_display(s_client_uid, s_client_name, nullptr, width, height, fps, guid, 0, false, 1, true, true);
    proc::setVDisplayDriverStatus(before.status, before.selection);
    return result;
  }

  bool removeSudovdaDisplay(const GUID &guid) {
    sudovda_scope_t scope;
    return rust_sudovda_remove(&guid);
  }

  bool removeVirtualDisplay(const GUID &guid) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::removeVirtualDisplay(guid) : rust_sudovda_remove(&guid);
  }

  void set_virtual_display_protected(const GUID &guid, const std::wstring &device_name, bool protect) {
    rust_vdisplay_set_protected(&guid, device_name.c_str(), protect);
  }

  bool is_virtual_display_protected(const GUID &guid) {
    return rust_vdisplay_is_protected(&guid);
  }

  bool is_virtual_display_protected(const std::wstring &device_name) {
    return rust_vdisplay_is_protected_name(device_name.c_str());
  }

  bool removeAllVirtualDisplays() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::removeAllVirtualDisplays() : rust_sudovda_remove_all();
  }

  void schedule_virtual_display_recovery_monitor(const VirtualDisplayRecoveryParams &params) {
    if (use_sunshine_driver()) {
      VDISPLAY_SUNSHINE::schedule_virtual_display_recovery_monitor(params);
    } else {
      schedule_sudovda_recovery_monitor(params);
    }
  }

  void cancel_virtual_display_recovery_monitor(const GUID &guid) {
    // The display may have been created by either backend before a
    // configuration change, so cancel the matching identity in both.
    VDISPLAY_SUNSHINE::cancel_virtual_display_recovery_monitor(guid);
    rust_sudovda_cancel_recovery(&guid);
  }

  void cancel_all_virtual_display_recovery_monitors() {
    // A retained display may have been created by either backend before a
    // configuration change. Cancellation is non-destructive and non-latching,
    // so cover both registries and allow the next session to arm fresh workers.
    VDISPLAY_SUNSHINE::cancel_all_virtual_display_recovery_monitors();
    rust_sudovda_cancel_all_recovery();
  }

  void request_virtual_display_recovery_shutdown() {
    VDISPLAY_SUNSHINE::request_virtual_display_recovery_shutdown();
    rust_sudovda_shutdown_recovery();
  }

  void join_virtual_display_recovery_monitors() {
    VDISPLAY_SUNSHINE::join_virtual_display_recovery_monitors();
    rust_sudovda_join_recovery();
  }

  bool is_virtual_display_guid_tracked(const GUID &guid) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::is_virtual_display_guid_tracked(guid) : rust_sudovda_is_tracked(&guid);
  }

  std::optional<std::string> resolveVirtualDisplayDeviceId(const std::wstring &display_name) {
    if (use_sunshine_driver()) return VDISPLAY_SUNSHINE::resolveVirtualDisplayDeviceId(display_name);
    return read_sudovda_string([&](void *context, rust_write_bytes_t write) {
      return rust_sudovda_resolve_device_id(platf::to_utf8(display_name).c_str(), context, write);
    });
  }

  std::optional<std::string> resolveVirtualDisplayDeviceIdForClient(const std::string &client_name) {
    if (use_sunshine_driver()) return VDISPLAY_SUNSHINE::resolveVirtualDisplayDeviceIdForClient(client_name);
    return read_sudovda_string([&](void *context, rust_write_bytes_t write) {
      return rust_sudovda_resolve_device_id_for_client(client_name.c_str(), context, write);
    });
  }

  std::optional<std::string> resolveActiveVirtualDisplayDeviceId(const std::string &preferred_output_identifier, const std::string &client_name, bool allow_any_fallback) {
    if (use_sunshine_driver()) return VDISPLAY_SUNSHINE::resolveActiveVirtualDisplayDeviceId(preferred_output_identifier, client_name, allow_any_fallback);
    return read_sudovda_string([&](void *context, rust_write_bytes_t write) {
      return rust_sudovda_resolve_active_device_id(preferred_output_identifier.c_str(), client_name.c_str(), allow_any_fallback, context, write);
    });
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
    if (stable_id.empty()) return resolveActiveVirtualDisplayDeviceId(preferred_output_identifier, client_name, allow_any_fallback);
    const auto stable_uuid = virtualDisplayUuidFromStableId(stable_id);
    GUID guid {};
    std::memcpy(&guid, stable_uuid.b8, sizeof(guid));
    return read_sudovda_string([&](void *context, rust_write_bytes_t write) {
      return rust_sudovda_resolve_stable_device_id(&guid, stable_id.c_str(), context, write);
    });
  }

  std::optional<std::string> resolveAnyVirtualDisplayDeviceId() {
    if (use_sunshine_driver()) return VDISPLAY_SUNSHINE::resolveAnyVirtualDisplayDeviceId();
    return read_sudovda_string(rust_sudovda_resolve_any_device_id);
  }

  bool is_virtual_display_output(const std::string &output_identifier) {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::is_virtual_display_output(output_identifier) : !output_identifier.empty() && rust_sudovda_classify_output(output_identifier.c_str()) == 1;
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
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::is_virtual_display_selection(output_identifier) : policy::is_virtual_display_selection(output_identifier, true);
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
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::isVirtualDisplayDriverInstalled() : rust_sudovda_is_installed();
  }

  std::vector<VirtualDisplayInfo> enumerateVirtualDisplays() {
    if (use_sunshine_driver()) return VDISPLAY_SUNSHINE::enumerateVirtualDisplays();
    std::vector<VirtualDisplayInfo> displays;
    rust_sudovda_enumerate(&displays, [](void *context, const char *device_name, const char *friendly_name, bool active, int width, int height) {
      static_cast<std::vector<VirtualDisplayInfo> *>(context)->push_back({platf::from_utf8(device_name), platf::from_utf8(friendly_name), active, width, height});
    });
    return displays;
  }

  bool has_active_physical_display() {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::has_active_physical_display() : sudovda_has_active_physical_display();
  }

  bool should_auto_enable_virtual_display() {
    return use_sunshine_driver() ? VDISPLAY_SUNSHINE::should_auto_enable_virtual_display() : sudovda_should_auto_enable_virtual_display();
  }

  ensure_display_result ensure_display(const std::optional<LUID> &required_adapter_luid) {
    const bool sunshine_backend = use_sunshine_driver();
    auto result = sunshine_backend ?
                    VDISPLAY_SUNSHINE::ensure_display(required_adapter_luid) :
                    sudovda_ensure_display(required_adapter_luid);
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
      case ensure_display_backend_e::none:
        return;
    }
  }

  bool has_retained_ensure_display() {
    // A retained display can outlive a configuration switch between
    // backends. Query both ownership registries instead of assuming the
    // currently selected backend owns all retained state.
    return VDISPLAY_SUNSHINE::has_retained_ensure_display();
  }

  std::vector<TrackedDisplayCleanupTarget> tracked_display_cleanup_targets() {
    auto result = VDISPLAY_SUNSHINE::tracked_display_cleanup_targets();
    rust_sudovda_get_cleanup_targets(&result, [](void *context, const GUID *guid, const std::uint8_t *device_id, std::size_t length) {
      TrackedDisplayCleanupTarget target;
      static_assert(sizeof(GUID) == sizeof(target.guid_bytes));
      std::memcpy(target.guid_bytes.data(), guid, sizeof(GUID));
      target.device_id.assign(reinterpret_cast<const char *>(device_id), length);
      target.backend = ensure_display_backend_e::sudovda;
      static_cast<std::vector<TrackedDisplayCleanupTarget> *>(context)->push_back(std::move(target));
    });
    return result;
  }

  bool tracked_display_cleanup_target_matches(const TrackedDisplayCleanupTarget &target) {
    switch (target.backend) {
      case ensure_display_backend_e::sunshine:
        return VDISPLAY_SUNSHINE::tracked_display_cleanup_target_matches(target.guid_bytes, target.device_id);
      case ensure_display_backend_e::sudovda: {
        GUID guid {};
        std::memcpy(&guid, target.guid_bytes.data(), sizeof(guid));
        return rust_sudovda_cleanup_target_matches(&guid, target.device_id.c_str());
      }
      case ensure_display_backend_e::none:
        return false;
    }
    return false;
  }

  bool remove_tracked_display_cleanup_target(const TrackedDisplayCleanupTarget &target) {
    switch (target.backend) {
      case ensure_display_backend_e::sunshine:
        return VDISPLAY_SUNSHINE::remove_tracked_display_cleanup_target(target);
      case ensure_display_backend_e::sudovda: {
        GUID guid {};
        std::memcpy(&guid, target.guid_bytes.data(), sizeof(guid));
        return rust_sudovda_remove_cleanup_target(&guid, target.device_id.c_str());
      }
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
    const auto sudovda = rust_sudovda_classify_output(output_identifier.c_str());
    if ((sunshine && *sunshine) || sudovda == 1) return true;
    if (!sunshine || sudovda == -1) return std::nullopt;
    return false;
  }

  void cleanup_retained_ensure_display() {
    // Each backend must remove the GUID it actually retained. Do not rebuild
    // a persistent identity here: driver-accepted state can diverge from the
    // deterministic probe UUID and may not be visible to Windows yet.
    VDISPLAY_SUNSHINE::cleanup_retained_ensure_display();
  }
}  // namespace VDISPLAY
