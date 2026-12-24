/**
 * @file src/stream_platform.cpp
 * @brief The platform behind the Rust streaming sessions.
 */
// standard includes
#include <memory>

// local includes
#include "globals.h"
#include "input.h"
#include "platform/common.h"
#include "rust_stream.h"
#include "stream_platform.h"
#include "thread_safe.h"
#ifdef _WIN32
  #include "platform/windows/misc.h"
#endif

namespace stream {
  namespace {
    struct input_link_t {
      safe::mail_t mail = std::make_shared<safe::mail_raw_t>();
      safe::mail_raw_t::event_t<input::touch_port_t> touch_port = mail->event<input::touch_port_t>(mail::touch_port);
      platf::feedback_queue_t feedback = mail->queue<platf::gamepad_feedback_msg_t>(mail::gamepad_feedback, platf::GAMEPAD_FEEDBACK_QUEUE_CAPACITY, false);
    };

    input_link_t &to_link(void *link) {
      return *static_cast<input_link_t *>(link);
    }

    void publish_touch_port(void *link, const rust_video_touch_port_t *port) {
      to_link(link).touch_port->raise(input::touch_port_t {
        {port->offset_x, port->offset_y, port->width, port->height, 0, 0, {port->output.data, port->output.length}},
        port->env_width,
        port->env_height,
        port->client_offset_x,
        port->client_offset_y,
        port->inverse_scale,
        port->logical_scale,
        port->env_logical_width,
        port->env_logical_height,
        port->generation,
        port->sequence,
        port->valid,
      });
    }

    void drain_feedback(void *link, void *context, bool (*send)(void *context, const rust_gamepad_feedback_t *message)) {
      // A retiring controller discards its queued output from another thread without waking
      // consumers, so peeking and then popping could wait forever on an item that is gone
      while (auto message = to_link(link).feedback->try_pop()) {
        const rust_gamepad_feedback_t raw {
          .type = static_cast<int>(message->type),
          .controller = message->id,
          .from_vigem = message->from_vigem,
          .speaker_epoch = nullptr,
          .data = reinterpret_cast<const std::uint8_t *>(&message->data),
          .length = sizeof(message->data),
        };
        if (message->type == platf::gamepad_feedback_e::speaker_pcm) {
          (void) controller_speaker_pcm::enqueue_if_current(message->speaker_epoch, message->data.speaker.generation, [&] {
            return send(context, &raw) ? 0 : -1;
          });
        } else {
          (void) send(context, &raw);
        }
      }
    }

    void *watch_cursor(void *context, void (*on_change)(void *context, const rust_host_cursor_t *cursor)) {
      return platf::watch_host_cursor([=](platf::host_cursor_t cursor) {
               const rust_host_cursor_t raw {cursor.visible, cursor.x, cursor.y, cursor.display_width, cursor.display_height, cursor.image_id, cursor.system_cursor, cursor.hot_x, cursor.hot_y, cursor.width, cursor.height, cursor.bgra.data(), cursor.bgra.size()};
               on_change(context, &raw);
             })
        .release();
    }

    const rust_stream_platform_t platform {
      .open_input_link = []() -> void * {
        return new input_link_t;
      },
      .close_input_link = [](void *link) {
        delete static_cast<input_link_t *>(link);
      },
      .open_input = [](void *link) {
        return input::open_context(to_link(link).mail);
      },
      .publish_touch_port = publish_touch_port,
      .drain_feedback = drain_feedback,
      .get_features = []() -> rust_stream_features_t {
        return {
#ifdef SUNSHINE_ENABLE_NV_TRUEHDR
          .truehdr = true,
#else
          .truehdr = false,
#endif
          .flags = platf::get_capabilities() | platf::platform_caps::client_key_repeat,
        };
      },
      .watch_cursor = watch_cursor,
      .unwatch_cursor = [](void *watcher) {
        delete static_cast<platf::deinit_t *>(watcher);
      },
#ifdef _WIN32
      .prepare_streaming = platf::streaming_will_start,
      .finish_streaming = platf::streaming_will_stop,
#endif
    };
  }  // namespace

  void init() {
    rust_stream_init(&platform);
  }
}  // namespace stream
