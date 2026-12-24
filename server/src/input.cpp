/**
 * @file src/input.cpp
 * @brief The platform input behind the Rust input handling.
 */
// standard includes
#include <algorithm>
#include <chrono>
#include <cstring>
#include <string>

// local includes
#include "globals.h"
#include "input.h"
#include "rust_video.h"
#include "video.h"
#include "rust_input.h"

namespace input {
  namespace {
    struct context_t {
      safe::mail_raw_t::event_t<touch_port_t> touch_port_event;
      platf::feedback_queue_t feedback_queue;
      touch_port_t port {};
      rust_input_geometry_t geometry {};
    };

    void run(void (*task)(void *), void *task_context, std::int64_t delay_us) {
      if (delay_us == 0) {
        task_pool.push(task, task_context);
      } else {
        task_pool.pushDelayed(task, std::chrono::microseconds(delay_us), task_context);
      }
    }

    const rust_input_geometry_t *view_geometry(void *context, std::uint64_t *generation) {
      auto &c = *static_cast<context_t *>(context);
      const auto latest = c.touch_port_event->view_if_newer(*generation);
      if (!latest) {
        return nullptr;
      }
      c.port = *latest;
      const auto &p = c.port;
      c.geometry = {p.offset_x, p.offset_y, p.width, p.height, p.env_width, p.env_height, p.env_logical_width, p.env_logical_height, p.client_offsetX, p.client_offsetY, p.scalar_inv, p.scalar_tpcoords, p.capture_generation, p.geometry_sequence, p.geometry_valid, {p.output_name.data(), p.output_name.size()}};
      return &c.geometry;
    }

    void free_context(void *context) {
      delete static_cast<context_t *>(context);
    }

    using speaker_epoch_t = std::shared_ptr<controller_speaker_pcm::producer_epoch>;

    const rust_input_host_t host {
      .run = run,
      .switch_display = rust_video_switch_display,
      .toggle_cursor = rust_video_toggle_cursor,
      .view_geometry = view_geometry,
      .free_context = free_context,
      .open_feedback = [](void *context) -> void * {
        return new platf::feedback_queue_t {static_cast<context_t *>(context)->feedback_queue};
      },
      .close_feedback = [](void *queue) {
        delete static_cast<platf::feedback_queue_t *>(queue);
      },
      .raise_feedback = [](void *queue_handle, const rust_gamepad_feedback_t *message, rust_feedback_admission_e admission) {
        auto &queue = **static_cast<platf::feedback_queue_t *>(queue_handle);
        platf::gamepad_feedback_msg_t msg {};
        msg.type = static_cast<platf::gamepad_feedback_e>(message->type);
        msg.id = message->controller;
        msg.from_vigem = message->from_vigem;
        if (message->speaker_epoch) {
          msg.speaker_epoch = *static_cast<speaker_epoch_t *>(message->speaker_epoch);
        }
        std::memcpy(&msg.data, message->data, std::min(message->length, sizeof(msg.data)));
        switch (admission) {
          case RUST_FEEDBACK_COALESCE:
            return platf::raise_gamepad_feedback(queue, std::move(msg));
          case RUST_FEEDBACK_APPEND:
            return queue.try_raise(std::move(msg));
          case RUST_FEEDBACK_REPLACE_TYPE:
            break;
        }
        const bool is_motion = msg.type == platf::gamepad_feedback_e::set_motion_event_state;
        return queue.raise_latest(std::move(msg), [type = msg.type, id = msg.id, is_motion, motion = msg.data.motion_event_state.motion_type](const auto &pending) {
          return pending.type == type && pending.id == id && (!is_motion || pending.data.motion_event_state.motion_type == motion);
        });
      },
      .discard_feedback = [](void *queue, std::uint16_t controller, int type) {
        (*static_cast<platf::feedback_queue_t *>(queue))->discard_if([controller, type](const auto &pending) {
          return pending.id == controller && (type < 0 || pending.type == static_cast<platf::gamepad_feedback_e>(type));
        });
      },
      .create_speaker_epoch = []() -> void * {
        return new speaker_epoch_t {std::make_shared<controller_speaker_pcm::producer_epoch>(0)};
      },
      .reset_speaker_epoch = [](void *epoch, std::uint32_t generation) {
        (*static_cast<speaker_epoch_t *>(epoch))->reset(generation);
      },
      .free_speaker_epoch = [](void *epoch) {
        delete static_cast<speaker_epoch_t *>(epoch);
      },
    };

    class deinit_t: public platf::deinit_t {
    public:
      ~deinit_t() override {
        rust_input_deinit();
      }
    };
  }  // namespace

  std::unique_ptr<platf::deinit_t> init() {
    rust_input_init(&host);
    return std::make_unique<deinit_t>();
  }

  bool probe_gamepads() {
    return !rust_input_probe_gamepads();
  }

  void *open_context(const safe::mail_t &mail) {
    return new context_t {
      mail->event<touch_port_t>(mail::touch_port),
      mail->queue<platf::gamepad_feedback_msg_t>(mail::gamepad_feedback, platf::GAMEPAD_FEEDBACK_QUEUE_CAPACITY, false),
    };
  }
}  // namespace input
