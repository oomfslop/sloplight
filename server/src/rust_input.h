#pragma once

#include "rust.h"

extern "C" {
  struct rust_gamepad_feedback_t {
    // gamepad_feedback_e
    int type;
    std::uint16_t controller;
    bool from_vigem;
    // From create_speaker_epoch, for speaker samples only
    void *speaker_epoch;
    // The type's member of gamepad_feedback_msg_t::data
    const std::uint8_t *data;
    std::size_t length;
  };

  enum rust_feedback_admission_e {
    // raise_gamepad_feedback
    RUST_FEEDBACK_COALESCE,
    // Replaces the controller's pending message of the type
    RUST_FEEDBACK_REPLACE_TYPE,
    // Only if there is room
    RUST_FEEDBACK_APPEND,
  };

  // Called on the task pool thread, except run and the feedback functions. context is the one given to rust_input_new.
  struct rust_input_host_t {
    void (*run)(void (*task)(void *), void *task_context, std::int64_t delay_us);
    void (*switch_display)(int index);
    void (*toggle_cursor)();
    // The geometry published since generation, valid until the next call; null if none
    const rust_input_geometry_t *(*view_geometry)(void *context, std::uint64_t *generation);
    void (*free_context)(void *context);
#ifdef _WIN32
    bool (*sync_thread_desktop)();
#endif
    // The feedback queue of the context, which may outlive it
    void *(*open_feedback)(void *context);
    void (*close_feedback)(void *queue);
    bool (*raise_feedback)(void *queue, const rust_gamepad_feedback_t *message, rust_feedback_admission_e admission);
    // Drops the controller's pending messages of the type, or all with -1
    void (*discard_feedback)(void *queue, std::uint16_t controller, int type);
    void *(*create_speaker_epoch)();
    void (*reset_speaker_epoch)(void *epoch, std::uint32_t generation);
    void (*free_speaker_epoch)(void *epoch);
  };

  void rust_input_init(const rust_input_host_t *host);
  void rust_input_deinit();
  // Whether some driver can provide a virtual controller, with what is missing in the log
  bool rust_input_probe_gamepads();
  // platform_caps
  std::uint32_t rust_input_get_capabilities();
  // Whether Vibeshine's own virtual gamepad driver works
  bool rust_input_has_gamepad_driver();
  // Streams ended: the host's own keyboard language holds again
  void rust_keyboard_language_clear();
}
