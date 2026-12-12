#pragma once

#include "input_geometry_snapshot.h"

#include <chrono>
#include <functional>
#include <utility>

namespace input::geometry {
  template<class Port>
  void apply_snapshot_to_port(Port &port, const platf::input_geometry_snapshot_t &snapshot) {
    if (snapshot.valid) {
      port.offset_x = snapshot.offset_x;
      port.offset_y = snapshot.offset_y;
      port.env_width = snapshot.desktop_width;
      port.env_height = snapshot.desktop_height;
    }
    port.capture_generation = snapshot.capture_generation;
    port.geometry_sequence = snapshot.geometry_sequence;
    port.geometry_valid = snapshot.valid;
    if constexpr (requires { port.geometry_target; }) {
      port.geometry_target = snapshot.target;
    }
  }

  // Touch-port updates use a last-write-wins event, so compare the version
  // again under the event lock at publication time. The preceding view is
  // only an optimization and may be stale if two encoder producers overlap.
  template<class Event, class Port>
  bool publish_monotonic_port(const Event &event, Port port) {
    return event->raise_monotonic(std::move(port), [](const auto &candidate, const auto &published) {
      return candidate.capture_generation < published.capture_generation ||
             (candidate.capture_generation == published.capture_generation &&
              candidate.geometry_sequence < published.geometry_sequence);
    });
  }

  // Close the shared capture's old-display admission window before draining
  // contexts that were queued while capture() was unwinding. Only an actual
  // reinitialization raises the reinit event; ordinary capture termination
  // still needs terminal geometry fanout without changing encoder teardown.
  template<class ReinitEvent, class Queue, class Contexts, class IsLive, class PublishTerminal>
  void terminalize_capture_contexts(
    ReinitEvent &reinit_event,
    Queue &pending_contexts,
    Contexts &active_contexts,
    bool reinitializing,
    IsLive &&is_live,
    PublishTerminal &&publish_terminal
  ) {
    if (reinitializing) {
      reinit_event.raise(true);
    }
    for (auto &pending : pending_contexts.drain()) {
      if (std::invoke(is_live, pending)) {
        active_contexts.emplace_back(std::move(pending));
      }
    }
    for (auto &context : active_contexts) {
      if (std::invoke(is_live, context)) {
        std::invoke(publish_terminal, context);
      }
    }
  }

  template<class Event, class Port>
  void publish_port_if_geometry_changed(const Event &event, Port port) {
    const auto latest = event->view(std::chrono::milliseconds::zero());
    if (!latest || latest->capture_generation != port.capture_generation ||
        latest->geometry_sequence != port.geometry_sequence || latest->geometry_valid != port.geometry_valid) {
      publish_monotonic_port(event, std::move(port));
    }
  }
}  // namespace input::geometry
