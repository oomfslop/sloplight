/**
 * @file src/display_helper_builder.cpp
 */

#include "display_helper_builder.h"

#ifdef _WIN32
  #include "src/display_device.h"
  #include "src/rtsp.h"

  #include <nlohmann/json.hpp>
#endif

namespace display_helper_integration {

  DisplayApplyBuilder &DisplayApplyBuilder::set_session(rtsp_stream::launch_session_t &session) {
    session_ = &session;
    mutable_session_ = &session;
    return *this;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::set_session(const rtsp_stream::launch_session_t &session) {
    session_ = &session;
    mutable_session_ = nullptr;
    return *this;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::set_action(const DisplayApplyAction action) {
    action_ = action;
    return *this;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::set_configuration(const display_device::SingleDisplayConfiguration &config) {
    configuration_ = config;
    return *this;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::clear_configuration() {
    configuration_.reset();
    return *this;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::set_virtual_display_watchdog(const bool enable) {
    enable_virtual_display_watchdog_ = enable;
    return *this;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::set_hdr_toggle_flag(const bool enable) {
    attach_hdr_toggle_flag_ = enable;
    return *this;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::set_topology(const DisplayTopologyDefinition &topology) {
    topology_ = topology;
    return *this;
  }

  DisplayTopologyDefinition &DisplayApplyBuilder::mutable_topology() {
    return topology_;
  }

  ActiveSessionState &DisplayApplyBuilder::mutable_session_overrides() {
    return session_overrides_;
  }

  DisplayApplyBuilder &DisplayApplyBuilder::set_virtual_display_arrangement(std::optional<VirtualDisplayArrangement> arrangement) {
    virtual_display_arrangement_ = arrangement;
    return *this;
  }

  DisplayApplyRequest DisplayApplyBuilder::build() const {
    DisplayApplyRequest request;
    request.action = action_;
    request.configuration = configuration_;
    request.session_overrides = session_overrides_;
    request.enable_virtual_display_watchdog = enable_virtual_display_watchdog_;
    request.attach_hdr_toggle_flag = attach_hdr_toggle_flag_;
    request.topology = topology_;
    request.session = session_;
    request.mutable_session = mutable_session_;
    request.virtual_display_arrangement = virtual_display_arrangement_;
    return request;
  }

#ifdef _WIN32
  std::string serialize(const DisplayApplyRequest &request) {
    static constexpr const char *layouts[] {"exclusive", "extended", "extended_primary", "extended_isolated", "extended_primary_isolated"};
    const auto &topology = request.topology;
    nlohmann::json refresh_rates = nlohmann::json::object();
    for (const auto &[device_id, rate] : topology.device_refresh_rate_overrides) {
      refresh_rates[device_id] = {{"num", rate.first}, {"den", rate.second}};
    }
    nlohmann::json json {
      {"action", static_cast<int>(request.action)},
      {"configuration", request.configuration ? nlohmann::json(*request.configuration) : nlohmann::json(nullptr)},
      {"topology", {
        {"topology", topology.topology},
        {"monitor_positions", topology.monitor_positions},
        {"primary_device", topology.primary_device.value_or("")},
        {"refresh_settings_baseline", topology.refresh_settings_baseline},
        {"device_refresh_rate_overrides", refresh_rates},
      }},
      {"hdr_toggle", request.attach_hdr_toggle_flag},
      {"layout", request.virtual_display_arrangement ? nlohmann::json(layouts[static_cast<int>(*request.virtual_display_arrangement)]) : nlohmann::json(nullptr)},
      {"watchdog", request.enable_virtual_display_watchdog},
      {"session", nullptr},
    };
    if (const auto *session = request.session) {
      const auto &overrides = request.session_overrides;
      json["session"] = {
        {"id", session->id},
        {"unique_id", session->unique_id},
        {"client_uuid", session->client_uuid},
        {"virtual_display", session->virtual_display},
        {"virtual_display_device_id", session->virtual_display_device_id},
        {"ready", session->virtual_display_ready_since.has_value()},
        {"active_virtual_display", overrides.virtual_display_override.value_or(session->virtual_display)},
        {"active_device_id", overrides.device_id_override.value_or(session->virtual_display_device_id)},
      };
    }
    return json.dump();
  }
#endif
}  // namespace display_helper_integration
