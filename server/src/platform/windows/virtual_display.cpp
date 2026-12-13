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

  VirtualDisplayCreationResult to_creation_result(const rust_vdisplay_display_t &display, bool sunshine) {
    VirtualDisplayCreationResult result {};
    if (display.display_name) result.display_name = platf::from_utf8(display.display_name);
    if (display.device_id) result.device_id = display.device_id;
    if (display.client_name) result.client_name = display.client_name;
    if (display.monitor_device_path) result.monitor_device_path = platf::from_utf8(display.monitor_device_path);
    result.reused_existing = display.reused_existing;
    if (!sunshine) {
      result.confirmed_active = true;
      result.ready_since = std::chrono::steady_clock::now();
      return result;
    }
    result.confirmed_active = display.confirmed_active;
    if (display.hdr_enabled >= 0) result.hdr_enabled = display.hdr_enabled == 1;
    if (display.ready_age_ns >= 0) result.ready_since = std::chrono::steady_clock::now() - std::chrono::nanoseconds(display.ready_age_ns);
    return result;
  }

  VDISPLAY::policy::creation_refresh_t get_creation_refresh(std::uint32_t fps, std::uint32_t base_fps_millihz, bool framegen_refresh_active, int framegen_refresh_multiplier, std::uint32_t height) {
    static const auto windows_build = platf::query_windows_version().build_number;
    return VDISPLAY::policy::resolve_creation_refresh(fps, base_fps_millihz, framegen_refresh_active ? framegen_refresh_multiplier : 1, height, windows_build);
  }

  std::int8_t to_rust_hdr(const std::optional<bool> &hdr) {
    return hdr ? static_cast<std::int8_t>(*hdr) : -1;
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
      get_creation_refresh(fps, base_fps_millihz, framegen_refresh_active, framegen_refresh_multiplier, height).requested_millihz,
      &guid, replace_existing, preserve_peer_displays, &result,
      [](void *context, const rust_vdisplay_display_t *display) {
        *static_cast<std::optional<VirtualDisplayCreationResult> *>(context) = to_creation_result(*display, false);
      }
    );
    return result;
  }

  rust_callback_t to_rust_callback(std::function<void()> failed, const char *label) {
    struct context_t {
      std::function<void()> failed;
      const char *label;
    };
    return {
      new context_t {std::move(failed), label},
      [](void *context) {
        const auto &[failed, label] = *static_cast<context_t *>(context);
        try {
          if (failed) failed();
        } catch (const std::exception &err) {
          BOOST_LOG(error) << label << " failure callback threw: " << err.what();
        } catch (...) {
          BOOST_LOG(error) << label << " failure callback threw an unknown exception.";
        }
      },
      [](void *context) {
        delete static_cast<context_t *>(context);
      },
    };
  }

  bool start_sudovda_watchdog(std::function<void()> failed) {
    return rust_sudovda_start_watchdog(to_rust_callback(std::move(failed), "SudoVDA watchdog"));
  }

  void schedule_recovery_monitor(const VDISPLAY::VirtualDisplayRecoveryParams &params, bool sunshine) {
    struct context_t {
      std::function<bool()> should_abort;
      decltype(params.on_recovery_success) on_recovery_success;
      bool sunshine;
    };
    const auto display_name = params.display_name ? std::optional {platf::to_utf8(*params.display_name)} : std::nullopt;
    const auto monitor_path = params.monitor_device_path ? std::optional {platf::to_utf8(*params.monitor_device_path)} : std::nullopt;
    const auto c_str = [](const auto &value) {
      return value ? value->c_str() : nullptr;
    };
    const auto refresh = get_creation_refresh(params.fps, params.base_fps_millihz, params.framegen_refresh_active, params.framegen_refresh_multiplier, params.height);
    const rust_vdisplay_recovery_t recovery {
      .guid = &params.guid,
      .width = params.width,
      .height = params.height,
      .fps = params.fps,
      .refresh_millihz = refresh.requested_millihz,
      .descriptor_millihz = refresh.descriptor_millihz,
      .hdr_requested = to_rust_hdr(params.hdr_requested),
      .requested_resolution_only = params.requested_resolution_only,
      .confirmed_active = params.confirmed_active_at_schedule,
      .client_uid = params.client_uid.c_str(),
      .client_name = params.client_name.c_str(),
      .hdr_profile = c_str(params.hdr_profile),
      .display_name = c_str(display_name),
      .device_id = c_str(params.device_id),
      .monitor_device_path = c_str(monitor_path),
      .max_attempts = params.max_attempts,
      .context = new context_t {params.should_abort, params.on_recovery_success, sunshine},
      .should_abort = [](void *context) {
        const auto &should_abort = static_cast<context_t *>(context)->should_abort;
        return should_abort && should_abort();
      },
      .on_success = [](void *context, const rust_vdisplay_display_t *display, rust_cancel_t cancel, const char *target, void **rollback) {
        *rollback = nullptr;
        const auto &[should_abort, on_success, sunshine] = *static_cast<context_t *>(context);
        if (!on_success) return true;
        try {
          if (auto publication = on_success(to_creation_result(*display, sunshine), [cancel] { return cancel.cancelled && cancel.cancelled(cancel.context); })) {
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
    if (sunshine) {
      rust_sunshine_schedule_recovery(&recovery);
    } else {
      rust_sudovda_schedule_recovery(&recovery);
    }
  }

  std::vector<std::string> get_physical_names(bool sunshine) {
    std::vector<std::string> names;
    rust_vdisplay_get_physical_names(sunshine, &names, [](void *context, const std::uint8_t *data, std::size_t length) {
      static_cast<std::vector<std::string> *>(context)->emplace_back(reinterpret_cast<const char *>(data), length);
    });
    return names;
  }

  template<typename F>
  std::optional<std::string> read_rust_string(F &&read) {
    std::string value;
    if (!read(&value, rust_write_string)) return std::nullopt;
    return value;
  }
}  // namespace

namespace VDISPLAY {
  std::optional<std::shared_ptr<void>> retain_borrow_native_resources() {
    std::shared_ptr<void> sunshine;
    if (const auto transport = rust_sunshine_retain_transport()) {
      sunshine.reset(const_cast<void *>(transport), [](void *transport) { rust_sunshine_release_transport(transport); });
    }
    void *sudovda_handle = nullptr;
    if (!rust_sudovda_duplicate_handle(&sudovda_handle)) return std::nullopt;
    std::shared_ptr<void> sudovda;
    if (sudovda_handle) sudovda.reset(sudovda_handle, [](void *handle) { CloseHandle(static_cast<HANDLE>(handle)); });
    return std::static_pointer_cast<void>(std::make_shared<std::vector<std::shared_ptr<void>>>(
      std::initializer_list<std::shared_ptr<void>> {sunshine, sudovda}));
  }

  void closeVDisplayDevice() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    rust_sunshine_close();
    rust_sudovda_close();
  }

  DRIVER_STATUS openVDisplayDevice() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return DRIVER_STATUS::FAILED;
    return static_cast<DRIVER_STATUS>(use_sunshine_driver() ? rust_sunshine_open() : rust_sudovda_open());
  }

  bool ensure_driver_is_ready() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return false;
    return use_sunshine_driver() ? rust_sunshine_ensure_ready() : rust_sudovda_ensure_ready();
  }

  bool startPingThread(std::function<void()> failCb) {
    if (use_sunshine_driver()) return rust_sunshine_start_watchdog(to_rust_callback(std::move(failCb), "Sunshine virtual display lease-feed"));
    return start_sudovda_watchdog(std::move(failCb));
  }

  void setWatchdogFeedingEnabled(bool enable) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    if (use_sunshine_driver()) {
      rust_sunshine_set_feeding(enable);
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
    return (use_sunshine_driver() ? rust_sunshine_set_render_adapter : rust_sudovda_set_render_adapter)(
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
    return (use_sunshine_driver() ? rust_sunshine_render_adapter_matches : rust_sudovda_render_adapter_matches)(
      &guid,
      &*desired.luid,
      std::string(context).c_str()
    );
  }

  void ensureVirtualDisplayRegistryDefaults() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    if (!use_sunshine_driver()) rust_sudovda_set_registry_defaults();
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
    bool replace_existing,
    bool preserve_peer_displays,
    bool requested_resolution_only
  ) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return {};
    if (!use_sunshine_driver()) {
      if (requested_resolution_only) return std::nullopt;
      return create_sudovda_display(s_client_uid, s_client_name, s_hdr_profile, width, height, fps, guid, base_fps_millihz, framegen_refresh_active, framegen_refresh_multiplier, replace_existing, preserve_peer_displays);
    }
    const auto refresh = get_creation_refresh(fps, base_fps_millihz, framegen_refresh_active, framegen_refresh_multiplier, height);
    const rust_sunshine_request_t request {
      .client_uid = s_client_uid,
      .client_name = s_client_name,
      .hdr_profile = s_hdr_profile,
      .width = width,
      .height = height,
      .fps = fps,
      .refresh_millihz = refresh.requested_millihz,
      .descriptor_millihz = refresh.descriptor_millihz,
      .guid = &guid,
      .hdr_requested = to_rust_hdr(hdr_requested),
      .replace_existing = replace_existing,
      .preserve_peers = preserve_peer_displays,
      .requested_resolution_only = requested_resolution_only,
    };
    std::optional<VirtualDisplayCreationResult> result;
    rust_sunshine_create(&request, &result, [](void *context, const rust_vdisplay_display_t *display) {
      *static_cast<std::optional<VirtualDisplayCreationResult> *>(context) = to_creation_result(*display, true);
    });
    return result;
  }

  bool hasOwnedSunshineVirtualDisplays() {
    return rust_sunshine_has_owned_displays();
  }

  bool allowsSharedCatalogCapture() {
    // The current create-backend choice does not identify an existing capture.
    // Keep inspecting Sunshine until its last owned lease has been released.
    return (!use_sunshine_driver() && !hasOwnedSunshineVirtualDisplays()) ||
           rust_sunshine_allows_shared_capture();
  }

  bool supportsRequestedResolutionCatalog() {
    return use_sunshine_driver() && rust_sunshine_supports_catalog();
  }

  std::optional<bool> virtualDisplayCatalogMatches(const GUID &guid, uint32_t width, uint32_t height, bool requested_only) {
    if (!use_sunshine_driver() && !hasOwnedSunshineVirtualDisplays()) return requested_only ? std::optional<bool> {} : std::optional<bool> {true};
    const auto matches = rust_sunshine_catalog_matches(&guid, width, height, requested_only);
    return matches < 0 ? std::nullopt : std::optional<bool> {matches == 1};
  }

  void applyHdrProfileToOutput(const char *s_client_name, const char *s_hdr_profile, const char *s_device_id) {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    rust_vdisplay_apply_hdr_profile(use_sunshine_driver(), s_client_name, s_hdr_profile, s_device_id);
  }

  void restorePhysicalHdrProfiles() {
    auto borrowed_output_mutation = display_helper::borrow::native_mutation_scope_t::enter(display_helper::borrow::helper_process().load(std::memory_order_acquire));
    if (!borrowed_output_mutation) return ;
    rust_vdisplay_restore_hdr_profiles();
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
    return use_sunshine_driver() ? rust_sunshine_remove(&guid) : rust_sudovda_remove(&guid);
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
    return use_sunshine_driver() ? rust_sunshine_remove_all() : rust_sudovda_remove_all();
  }

  void schedule_virtual_display_recovery_monitor(const VirtualDisplayRecoveryParams &params) {
    schedule_recovery_monitor(params, use_sunshine_driver());
  }

  void cancel_virtual_display_recovery_monitor(const GUID &guid) {
    // The display may have been created by either backend before a
    // configuration change, so cancel the matching identity in both.
    rust_sunshine_cancel_recovery(&guid);
    rust_sudovda_cancel_recovery(&guid);
  }

  void cancel_all_virtual_display_recovery_monitors() {
    // A retained display may have been created by either backend before a
    // configuration change. Cancellation is non-destructive and non-latching,
    // so cover both registries and allow the next session to arm fresh workers.
    rust_sunshine_cancel_all_recovery();
    rust_sudovda_cancel_all_recovery();
  }

  void request_virtual_display_recovery_shutdown() {
    rust_sunshine_shutdown_recovery();
    rust_sudovda_shutdown_recovery();
  }

  void join_virtual_display_recovery_monitors() {
    rust_sunshine_join_recovery();
    rust_sudovda_join_recovery();
  }

  bool is_virtual_display_guid_tracked(const GUID &guid) {
    return use_sunshine_driver() ? rust_sunshine_is_tracked(&guid) : rust_sudovda_is_tracked(&guid);
  }

  std::optional<std::string> resolveVirtualDisplayDeviceId(const std::wstring &display_name) {
    return read_rust_string([&](void *context, rust_write_bytes_t write) {
      return rust_vdisplay_resolve_device_id(use_sunshine_driver(), platf::to_utf8(display_name).c_str(), context, write);
    });
  }

  std::optional<std::string> resolveVirtualDisplayDeviceIdForClient(const std::string &client_name) {
    return read_rust_string([&](void *context, rust_write_bytes_t write) {
      return rust_vdisplay_resolve_device_id_for_client(use_sunshine_driver(), client_name.c_str(), context, write);
    });
  }

  std::optional<std::string> resolveActiveVirtualDisplayDeviceId(const std::string &preferred_output_identifier, const std::string &client_name, bool allow_any_fallback) {
    return read_rust_string([&](void *context, rust_write_bytes_t write) {
      return rust_vdisplay_resolve_active_device_id(use_sunshine_driver(), preferred_output_identifier.c_str(), client_name.c_str(), allow_any_fallback, context, write);
    });
  }

  std::optional<std::string> resolveActiveVirtualDisplayDeviceIdForStableId(
    const std::string &stable_id,
    const std::string &preferred_output_identifier,
    const std::string &client_name,
    bool allow_any_fallback
  ) {
    const bool sunshine = use_sunshine_driver();
    if (!sunshine && stable_id.empty()) return resolveActiveVirtualDisplayDeviceId(preferred_output_identifier, client_name, allow_any_fallback);
    GUID guid {};
    if (!stable_id.empty()) {
      const auto stable_uuid = virtualDisplayUuidFromStableId(stable_id);
      std::memcpy(&guid, stable_uuid.b8, sizeof(guid));
    }
    return read_rust_string([&](void *context, rust_write_bytes_t write) {
      return sunshine ?
               rust_sunshine_resolve_stable_device_id(&guid, stable_id.c_str(), preferred_output_identifier.c_str(), client_name.c_str(), allow_any_fallback, context, write) :
               rust_sudovda_resolve_stable_device_id(&guid, stable_id.c_str(), context, write);
    });
  }

  std::optional<std::string> resolveAnyVirtualDisplayDeviceId() {
    return read_rust_string([](void *context, rust_write_bytes_t write) {
      return rust_vdisplay_resolve_any_device_id(use_sunshine_driver(), context, write);
    });
  }

  bool is_virtual_display_output(const std::string &output_identifier) {
    return use_sunshine_driver() ? is_sunshine_virtual_display_output(output_identifier) : !output_identifier.empty() && rust_vdisplay_classify_output(false, output_identifier.c_str()) == 1;
  }

  bool is_sunshine_virtual_display_output(const std::string &output_identifier) {
    return rust_vdisplay_classify_output(true, output_identifier.c_str()) == 1;
  }

  bool driver_supports_frame_push_capture() {
#if defined(SUNSHINE_ENABLE_FRAME_PUSH_CAPTURE) && SUNSHINE_ENABLE_FRAME_PUSH_CAPTURE
    return rust_sunshine_supports_frame_push();
#else
    return false;
#endif
  }

  std::optional<FramePushTarget> frame_push_target_for_output(const std::string &output_identifier) {
#if defined(SUNSHINE_ENABLE_FRAME_PUSH_CAPTURE) && SUNSHINE_ENABLE_FRAME_PUSH_CAPTURE
    if (!use_sunshine_driver()) return std::nullopt;
    rust_frame_push_target_t target {};
    FramePushTarget result {};
    if (!rust_sunshine_get_frame_push_target(output_identifier.c_str(), &target, &result.control_device_path, [](void *context, const wchar_t *path) {
          *static_cast<std::wstring *>(context) = path;
        })) {
      return std::nullopt;
    }
    result.lease_id = target.lease_id;
    result.display_id = target.display_id;
    result.display_generation = target.display_generation;
    result.width = target.width;
    result.height = target.height;
    result.format = target.format;
    result.color_space = target.color_space;
    result.adapter_luid_low_part = target.adapter_luid_low_part;
    result.adapter_luid_high_part = target.adapter_luid_high_part;
    std::copy(std::begin(target.owner_capability), std::end(target.owner_capability), result.owner_capability.begin());
    return result;
#else
    (void) output_identifier;
    return std::nullopt;
#endif
  }

  bool is_virtual_display_selection(const std::string &output_identifier) {
    return policy::is_virtual_display_selection(output_identifier, !use_sunshine_driver());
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
    return use_sunshine_driver() ? rust_sunshine_is_installed() : rust_sudovda_is_installed();
  }

  std::vector<VirtualDisplayInfo> enumerateVirtualDisplays() {
    std::vector<VirtualDisplayInfo> displays;
    rust_vdisplay_enumerate(use_sunshine_driver(), &displays, [](void *context, const char *device_name, const char *friendly_name, bool active, int width, int height) {
      static_cast<std::vector<VirtualDisplayInfo> *>(context)->push_back({platf::from_utf8(device_name), platf::from_utf8(friendly_name), active, width, height});
    });
    return displays;
  }

  bool has_active_physical_display() {
    const auto names = get_physical_names(use_sunshine_driver());
    if (names.empty()) {
      BOOST_LOG(debug) << "No active physical display found, returning false";
      return false;
    }
    return platf::configured_capture_adapter_has_output(names);
  }

  bool should_auto_enable_virtual_display() {
    if (!isVirtualDisplayDriverInstalled()) {
      BOOST_LOG(warning) << (use_sunshine_driver() ? "Virtual display driver not available, not enabling virtual display." : "Suda VDA driver not installed, not enabling virtual display.");
      return false;
    }
    if (has_active_physical_display()) {
      BOOST_LOG(debug) << "Active physical display detected, not enabling virtual display.";
      return false;
    }
    return true;
  }

  // Host-owned probe displays are disabled, so this never creates one
  ensure_display_result ensure_display(const std::optional<LUID> &required_adapter_luid) {
    const bool sunshine = use_sunshine_driver();
    ensure_display_result result;
    result.backend = sunshine ? ensure_display_backend_e::sunshine : ensure_display_backend_e::sudovda;
    const auto names = get_physical_names(sunshine);
    if (!names.empty()) {
      if (!required_adapter_luid || platf::adapter_drives_any_output(*required_adapter_luid, names) != platf::adapter_output_match_e::no_match) {
        result.readiness = ensure_display_readiness_e::existing_display;
      } else {
        BOOST_LOG(info)
          << "Encoder probe deferred: the requested adapter has no active physical output, and host-owned probe displays are disabled while a physical desktop exists.";
      }
      return result;
    }
    BOOST_LOG(info) << "Encoder probe deferred until a requesting client owns a usable display.";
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

  void cleanup_ensure_display(const ensure_display_result &) {
  }

  bool has_retained_ensure_display() {
    return false;
  }

  std::vector<TrackedDisplayCleanupTarget> tracked_display_cleanup_targets() {
    std::vector<TrackedDisplayCleanupTarget> result;
    for (const auto &[sunshine, backend] : {std::pair {true, ensure_display_backend_e::sunshine}, std::pair {false, ensure_display_backend_e::sudovda}}) {
      std::pair context {&result, backend};
      rust_vdisplay_get_cleanup_targets(sunshine, &context, [](void *context, const GUID *guid, const std::uint8_t *device_id, std::size_t length) {
        const auto &[targets, backend] = *static_cast<std::pair<std::vector<TrackedDisplayCleanupTarget> *, ensure_display_backend_e> *>(context);
        TrackedDisplayCleanupTarget target;
        static_assert(sizeof(GUID) == sizeof(target.guid_bytes));
        std::memcpy(target.guid_bytes.data(), guid, sizeof(GUID));
        target.device_id.assign(reinterpret_cast<const char *>(device_id), length);
        target.backend = backend;
        targets->push_back(std::move(target));
      });
    }
    return result;
  }

  bool tracked_display_cleanup_target_matches(const TrackedDisplayCleanupTarget &target) {
    if (target.backend == ensure_display_backend_e::none) return false;
    GUID guid {};
    std::memcpy(&guid, target.guid_bytes.data(), sizeof(guid));
    return rust_vdisplay_cleanup_target_matches(target.backend == ensure_display_backend_e::sunshine, &guid, target.device_id.c_str());
  }

  bool remove_tracked_display_cleanup_target(const TrackedDisplayCleanupTarget &target) {
    if (target.backend == ensure_display_backend_e::none) return false;
    GUID guid {};
    std::memcpy(&guid, target.guid_bytes.data(), sizeof(guid));
    return rust_vdisplay_remove_cleanup_target(target.backend == ensure_display_backend_e::sunshine, &guid, target.device_id.c_str());
  }

  std::optional<bool> is_any_managed_virtual_display_output(const std::string &output_identifier) {
    if (output_identifier.empty()) return std::nullopt;
    const auto tracked_targets = tracked_display_cleanup_targets();
    if (std::any_of(tracked_targets.begin(), tracked_targets.end(), [&](const auto &target) {
          return boost::iequals(target.device_id, output_identifier);
        })) {
      return true;
    }
    const auto sunshine = rust_vdisplay_classify_output(true, output_identifier.c_str());
    const auto sudovda = rust_vdisplay_classify_output(false, output_identifier.c_str());
    if (sunshine == 1 || sudovda == 1) return true;
    if (sunshine == -1 || sudovda == -1) return std::nullopt;
    return false;
  }

  void cleanup_retained_ensure_display() {
  }
}  // namespace VDISPLAY
