"""Compile production display-helper recovery control flow with fake collaborators.

Usage: python3 tests/unit/test_display_helper_recovery.py [repo]
       python3 tests/unit/test_display_helper_recovery.py [repo] [integration-source]
       append --compiler <c++ compiler> to use an explicit compiler
       append --retain-source <path> to keep the generated C++ translation unit

The source override allows the recovery behavior to be checked against a
before/after file. Windows APIs are not used.
"""
import pathlib
import re
import subprocess
import sys
import tempfile


args = sys.argv[1:]
compiler = "g++"
retained_source = None
if "--compiler" in args:
    compiler_index = args.index("--compiler")
    compiler = args[compiler_index + 1]
    del args[compiler_index:compiler_index + 2]
if "--retain-source" in args:
    retain_index = args.index("--retain-source")
    retained_source = pathlib.Path(args[retain_index + 1])
    del args[retain_index:retain_index + 2]
root = pathlib.Path(args[0]).resolve() if args else pathlib.Path(__file__).resolve().parents[2]
integration_path = pathlib.Path(args[1]) if len(args) > 1 else root / "src/platform/windows/display_helper_integration.cpp"


def function(source, signature):
    # Formatting may wrap a production signature without changing its API.
    tokens = re.findall(r"[A-Za-z_]\w*|::|[^\w\s]", signature)
    match = re.search(r"\s*".join(re.escape(token) for token in tokens), source)
    if match is None:
        raise ValueError(f"Production function not found: {signature}")
    start = match.start()
    brace = source.index("{", start)
    depth = 1
    end = brace + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[start:end]


integration_source = integration_path.read_text()
integration = function(integration_source, "bool revert(const bool prefer_golden_if_current_missing, const bool override_managed_ownership")
config_source = (root / "src/config.cpp").read_text()
# The configuration transition is inside the native apply_config_now flow; retain a
# wiring guard while the integration behavior test below exercises disabled cleanup.
assert "display_helper_integration::revert(true, false, state.allow_disabled_recovery());" in config_source, \
    "configuration disable transition must request explicit disabled recovery"
has_disabled_recovery_parameter = "allow_disabled_recovery" in integration[:integration.index("{")]
has_recovery_ticket_parameter = "RecoveryTicket" in integration[:integration.index("{")]
has_ownership_policy_parameter = "RevertOwnershipPolicy" in integration[:integration.index("{")]
has_final_restore_policy_parameter = "FinalRestoreDisplayPolicy" in integration[:integration.index("{")]
integration_wrapper = "" if has_disabled_recovery_parameter else "\n  bool revert(bool prefer, bool override_owner, bool) { return revert(prefer, override_owner); }\n"
ticket_declaration = "" if not has_recovery_ticket_parameter else r'''
  struct RecoveryTicket {
    std::uint64_t id = 0;
    std::uint64_t connection_generation = 0;
  };
  enum class RevertOwnershipPolicy { AllOwnersMustRelease, RetainPausedNormalGame };
  enum class FinalRestoreDisplayPolicy { Retain, RemoveAfterRestore };
  bool revert(bool, bool, bool, RecoveryTicket * = nullptr OWNERSHIP_DEFAULT FINAL_RESTORE_DEFAULT);
  struct FakeOrphanRecoveryMonitor {
    struct incident_t {
      RecoveryTicket ticket;
      std::vector<VDISPLAY::TrackedDisplayCleanupTarget> targets;
      std::set<std::string> known_physical_output_ids;
      bool remove_after_restore {false};
      std::uint64_t cleanup_generation {0};
      std::uint64_t control_generation {0};
    };
    std::optional<incident_t> published;
    void publish(incident_t incident) { published = std::move(incident); }
  };
  FakeOrphanRecoveryMonitor &orphan_recovery_monitor() {
    static FakeOrphanRecoveryMonitor monitor;
    return monitor;
  }
'''

ticket_declaration = ticket_declaration.replace("OWNERSHIP_DEFAULT", ", RevertOwnershipPolicy = RevertOwnershipPolicy::AllOwnersMustRelease" if has_ownership_policy_parameter else "")
ticket_declaration = ticket_declaration.replace("FINAL_RESTORE_DEFAULT", ", FinalRestoreDisplayPolicy = FinalRestoreDisplayPolicy::Retain" if has_final_restore_policy_parameter else "")

program = r'''
#include <atomic>
#include <array>
#include <cassert>
#include <chrono>
#include <cstdint>
#include <iostream>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <vector>
#include "src/platform/windows/display_helper_borrow_gate.h"

using namespace std::chrono_literals;
namespace display_helper::borrow {
  inline std::atomic<bool> &helper_process() { static std::atomic<bool> value {false}; return value; }
  class native_mutation_scope_t {
  public:
    static native_mutation_scope_t enter(bool wait) {
      native_mutation_scope_t result;
      result.scope_ = wait ? process_gate().wait_enter() : process_gate().try_enter();
      return result;
    }
    explicit operator bool() const { return static_cast<bool>(scope_); }
  private:
    gate_t::scope_t scope_;
  };
}
struct NullLog { template<class T> NullLog &operator<<(const T &) { return *this; } };
#define BOOST_LOG(level) NullLog {}

namespace integration_fake {
  int ownership_checks = 0, cancels = 0, verification_invalidations = 0;
  int queue_clears = 0, helper_calls = 0, helper_starts = 0, revert_sends = 0, active_clears = 0;
  bool cleanup_allowed = true, physical_restore_allowed = true, helper_start_result = true, send_result = true;
  bool helper_force = false, helper_override = false, last_prefer_golden = false;
  bool helper_automation_enabled = true;
  std::mutex execution_mutex;
  std::atomic<bool> restore_expected {false};
  std::atomic<long long> last_revert {0};
  std::atomic<unsigned long long> restore_generation {0};
  std::atomic<std::uint64_t> cleanup_generation {0}, control_generation {0};
  void reset() {
    ownership_checks = cancels = verification_invalidations = queue_clears = 0;
    helper_calls = helper_starts = revert_sends = active_clears = 0;
    cleanup_allowed = physical_restore_allowed = helper_start_result = send_result = true;
    helper_force = helper_override = last_prefer_golden = false;
    helper_automation_enabled = true;
    restore_expected.store(false); last_revert.store(0); restore_generation.store(0);
    cleanup_generation.store(0); control_generation.store(0);
  }
}
namespace config {
  struct VideoDD { bool config_revert_on_disconnect = false; };
  struct Video { VideoDD dd; };
  Video video;
}
namespace remote_display_topology {
  struct Topology {
    bool generic_virtual_display_cleanup_allowed() { ++integration_fake::ownership_checks; return integration_fake::cleanup_allowed; }
    bool physical_display_restore_allowed() { return integration_fake::physical_restore_allowed; }
  };
  Topology &instance() { static Topology topology; return topology; }
}
namespace proc { void defer_display_revert() {} }
namespace VDISPLAY {
  enum class ensure_display_backend_e { none, sunshine, sudovda };
  struct TrackedDisplayCleanupTarget {
    std::array<std::uint8_t, 16> guid_bytes {};
    std::string device_id;
    ensure_display_backend_e backend {ensure_display_backend_e::none};
  };
  std::vector<TrackedDisplayCleanupTarget> targets;
  std::vector<TrackedDisplayCleanupTarget> tracked_display_cleanup_targets() { return targets; }
  void cancel_all_virtual_display_recovery_monitors() { ++integration_fake::cancels; }
}
namespace platf::display_helper_client {
  bool send_revert(std::string, std::uint64_t *connection_generation = nullptr) {
    ++integration_fake::revert_sends;
    if (connection_generation && integration_fake::send_result) *connection_generation = 7;
    VDISPLAY::targets.push_back({{}, "created-during-dispatch"});
    return integration_fake::send_result;
  }
}
namespace {
  std::mutex &pending_apply_execution_mutex() { return integration_fake::execution_mutex; }
  void invalidate_apply_verification() { ++integration_fake::verification_invalidations; }
  void clear_pending_apply_queue_locked() { ++integration_fake::queue_clears; }
  [[maybe_unused]] bool ensure_helper_started(bool force, bool override_ownership);
  [[maybe_unused]] bool ensure_helper_started() { return ensure_helper_started(false, false); }
  [[maybe_unused]] bool ensure_helper_started(bool force, bool override_ownership) {
    ++integration_fake::helper_calls;
    integration_fake::helper_force = force;
    integration_fake::helper_override = override_ownership;
    if (!integration_fake::helper_automation_enabled && !override_ownership) return false;
    ++integration_fake::helper_starts;
    return integration_fake::helper_start_result;
  }
  std::string build_revert_payload(bool prefer, std::optional<std::uint64_t> = std::nullopt) {
    integration_fake::last_prefer_golden = prefer; return "{}";
  }
  [[maybe_unused]] std::set<std::string> capture_known_physical_output_ids() { return {"physical"}; }
  long long now_steady_us() { return 42; }
  auto &g_restore_expected = integration_fake::restore_expected;
  auto &g_last_revert_us = integration_fake::last_revert;
  auto &g_restore_generation = integration_fake::restore_generation;
  [[maybe_unused]] auto &g_final_restore_cleanup_generation = integration_fake::cleanup_generation;
  [[maybe_unused]] auto &g_last_apply_generation = integration_fake::control_generation;
  void clear_active_session() { ++integration_fake::active_clears; }
}
namespace display_helper_integration {
''' + ticket_declaration + integration + r'''
''' + integration_wrapper + r'''
}

#if HAS_OWNERSHIP_POLICY
static void test_paused_normal_restore_retains_removal_guard() {
  using namespace integration_fake;
  using namespace display_helper_integration;
  reset(); cleanup_allowed = false;
  assert(revert(true, false, false, nullptr, RevertOwnershipPolicy::RetainPausedNormalGame));
  assert(revert_sends == 1 && cancels == 1);
  assert(!orphan_recovery_monitor().published); // no device-removal observer authority
  reset(); cleanup_allowed = false; physical_restore_allowed = false;
  assert(!revert(true, false, false, nullptr, RevertOwnershipPolicy::RetainPausedNormalGame));
  assert(revert_sends == 0 && cancels == 0); // Remote Monitor/capture remains protected
}
#endif

static void test_disabled_configuration_still_cleans_up_existing_mutation() {
  using namespace integration_fake;
  reset();
  config::video.dd.config_revert_on_disconnect = false;
  assert(!config::video.dd.config_revert_on_disconnect);
  // This public explicit cleanup has no configuration-enabled input: its behavior
  // must retire an existing mutation even when new automatic actions are disabled.
  helper_automation_enabled = false;
  assert(display_helper_integration::revert(false, false, true));
  assert(ownership_checks == 1 && cancels == 1 && verification_invalidations == 1);
  assert(queue_clears == 1 && helper_calls == 1 && helper_starts == 1 && revert_sends == 1);
#if HAS_DISABLED_RECOVERY
  assert(!helper_force && helper_override);
#endif
  assert(!last_prefer_golden);
  assert(restore_expected.load() && restore_generation.load() == 1);
  assert(active_clears == 1);
}

static void test_ordinary_disabled_revert_does_not_start_or_send() {
  using namespace integration_fake;
  reset(); config::video.dd.config_revert_on_disconnect = false;
  helper_automation_enabled = false;
  assert(!display_helper_integration::revert(true, false, false));
  assert(helper_calls == 1 && helper_starts == 0 && revert_sends == 0);
  assert(!restore_expected.load() && restore_generation.load() == 0);
}

static void test_foreign_owner_defers_without_touching_recovery() {
  using namespace integration_fake;
  reset(); cleanup_allowed = false;
  assert(!display_helper_integration::revert(true, false, false));
  assert(ownership_checks == 1 && cancels == 0 && verification_invalidations == 0);
  assert(queue_clears == 0 && helper_starts == 0 && revert_sends == 0 && active_clears == 0);
  reset(); cleanup_allowed = false;
  assert(display_helper_integration::revert(true, true, false));
  assert(ownership_checks == 1 && cancels == 1 && helper_starts == 1 && revert_sends == 1);
}

static void test_failed_helper_start_and_failed_send_never_report_success() {
  using namespace integration_fake;
  reset(); helper_start_result = false;
  assert(!display_helper_integration::revert(false, true, false));
  assert(helper_starts == 1 && revert_sends == 0 && !restore_expected.load());
  reset(); send_result = false;
  assert(!display_helper_integration::revert(false, true, false));
  assert(helper_starts == 1 && revert_sends == 1 && !restore_expected.load());
#if HAS_RECOVERY_TICKET
  // A failed dispatch consumes its identity so a delayed completion cannot
  // be attributed to a later request.
  assert(restore_generation.load() == 1);
#else
  assert(restore_generation.load() == 0);
#endif
}

#if HAS_RECOVERY_TICKET
static void test_incident_captures_targets_before_dispatch_and_rejects_failed_or_override_dispatch() {
  using namespace integration_fake;
  auto &monitor = display_helper_integration::orphan_recovery_monitor();
  reset(); VDISPLAY::targets = {{{}, "pre-existing-orphan", VDISPLAY::ensure_display_backend_e::sunshine}};
  monitor.published.reset();
  display_helper_integration::RecoveryTicket ticket;
  assert(display_helper_integration::revert(true, false, false, &ticket));
  assert(ticket.id == 1 && ticket.connection_generation == 7);
  assert(monitor.published && monitor.published->ticket.id == ticket.id);
  assert(monitor.published->targets.size() == 1);
  assert(monitor.published->targets.front().device_id == "pre-existing-orphan");
  assert(monitor.published->targets.front().backend == VDISPLAY::ensure_display_backend_e::sunshine);
  assert(!monitor.published->remove_after_restore); // ordinary REVERT retains displays

  reset(); send_result = false; monitor.published.reset();
  assert(!display_helper_integration::revert(true, false, false, &ticket));
  assert(ticket.id == 0 && ticket.connection_generation == 0 && !monitor.published);

  reset(); monitor.published.reset();
  assert(display_helper_integration::revert(true, true, false, &ticket));
  assert(!monitor.published);
}
#endif

#if HAS_FINAL_RESTORE_POLICY
static void test_final_restore_incident_preserves_policy_and_generations() {
  using namespace integration_fake;
  using namespace display_helper_integration;
  struct Case { RevertOwnershipPolicy owner; FinalRestoreDisplayPolicy display; bool removes; };
  const std::array cases {
    Case {RevertOwnershipPolicy::AllOwnersMustRelease, FinalRestoreDisplayPolicy::Retain, false},
    Case {RevertOwnershipPolicy::AllOwnersMustRelease, FinalRestoreDisplayPolicy::RemoveAfterRestore, true},
    Case {RevertOwnershipPolicy::RetainPausedNormalGame, FinalRestoreDisplayPolicy::Retain, false},
    Case {RevertOwnershipPolicy::RetainPausedNormalGame, FinalRestoreDisplayPolicy::RemoveAfterRestore, false},
  };
  auto &monitor = orphan_recovery_monitor();
  for (const auto &test : cases) {
    reset(); monitor.published.reset();
    VDISPLAY::targets = {{{}, "pre-existing-orphan", VDISPLAY::ensure_display_backend_e::sunshine}};
    cleanup_generation.store(11); control_generation.store(23);
    assert(revert(true, false, false, nullptr, test.owner, test.display));
    assert(monitor.published);
    assert(monitor.published->remove_after_restore == test.removes);
    assert(monitor.published->cleanup_generation == 11);
    assert(monitor.published->control_generation == 23);
  }
}
#endif

int main() {
#if HAS_OWNERSHIP_POLICY
  test_paused_normal_restore_retains_removal_guard();
#endif
  test_disabled_configuration_still_cleans_up_existing_mutation();
  test_ordinary_disabled_revert_does_not_start_or_send();
  test_foreign_owner_defers_without_touching_recovery();
  test_failed_helper_start_and_failed_send_never_report_success();
#if HAS_RECOVERY_TICKET
  test_incident_captures_targets_before_dispatch_and_rejects_failed_or_override_dispatch();
#endif
#if HAS_FINAL_RESTORE_POLICY
  test_final_restore_incident_preserves_policy_and_generations();
#endif
  std::cout << "display-helper recovery cases passed\n";
}
'''

with tempfile.TemporaryDirectory(prefix="display-helper-recovery-") as temporary:
    directory = pathlib.Path(temporary)
    source = directory / "test.cpp"
    source.write_text(program)
    if retained_source is not None:
        retained_source.parent.mkdir(parents=True, exist_ok=True)
        retained_source.write_text(program)
    binary = directory / "test"
    subprocess.run([compiler, "-std=c++20", "-Wall", "-Wextra", "-Werror", "-Wno-unused-parameter", f"-DHAS_OWNERSHIP_POLICY={int(has_ownership_policy_parameter)}", f"-DHAS_FINAL_RESTORE_POLICY={int(has_final_restore_policy_parameter)}", f"-DHAS_DISABLED_RECOVERY={int(has_disabled_recovery_parameter)}", f"-DHAS_RECOVERY_TICKET={int(has_recovery_ticket_parameter)}", "-I", str(root), str(source), "-o", str(binary)], check=True)
    subprocess.run([str(binary)], check=True)
