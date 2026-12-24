/**
 * @file src/rust_ipc.h
 * @brief The Windows Graphics Capture helper's session and the driver's frame push in crates/server. Windows only.
 */
#pragma once

#include "rust.h"

struct _LUID;
struct ID3D11Device;
struct ID3D11DeviceContext;
struct ID3D11Texture2D;

extern "C" {
  struct rust_ipc_options_t {
    int framerate;
    int framerate_x100;
    bool dynamic_range;
    bool prefer_sdr_10bit;
    bool force_sdr;
    bool rtx_hdr_active;
    bool vrr_low_latency;
    bool advanced_color;  ///< the captured display is in HDR/Advanced Color already
  };

  struct rust_ipc_state_t {
    bool stop_requested;
    bool initialized;
    bool should_swap_to_dxgi;
    bool should_reinit;
  };

  struct rust_ipc_session_t;
  struct rust_ipc_record_t;

  // The helper starts in rust_ipc_initialize. All but get_state, request_stop and
  // set_admission_fps belong to the capture thread. The int results are platf::capture_e.
  rust_ipc_session_t *rust_ipc_new(const rust_ipc_options_t *options, const char *display_name, ID3D11Device *device);
  void rust_ipc_free(rust_ipc_session_t *session);
  rust_ipc_state_t rust_ipc_get_state(const rust_ipc_session_t *session);
  void rust_ipc_request_stop(const rust_ipc_session_t *session);
  // (Re)starts the helper unless it runs; note_adapter gets the adapter it will capture on
  void rust_ipc_initialize(const rust_ipc_session_t *session, void (*note_adapter)(const struct _LUID *luid, const char *display_name));
  // False when stopped or the helper needs a restart
  bool rust_ipc_set_cursor_visible(const rust_ipc_session_t *session, bool visible);
  bool rust_ipc_set_admission_fps(const rust_ipc_session_t *session, int fps);
  int rust_ipc_wait_for_frame(const rust_ipc_session_t *session, std::uint32_t timeout_ms);
  // Leaves the keyed mutex locked until rust_ipc_release_frame; the texture has a reference for the caller
  int rust_ipc_lock_frame(const rust_ipc_session_t *session, ID3D11Texture2D **texture, std::uint64_t *qpc);
  // Waits, then locks
  int rust_ipc_acquire(const rust_ipc_session_t *session, std::uint32_t timeout_ms, ID3D11Texture2D **texture, std::uint64_t *qpc);
  void rust_ipc_release_frame(const rust_ipc_session_t *session);
  // Marks the newest frame as consumed without the keyed mutex. The helper can publish again before
  // the encoder locks the texture: the record tells which frame it then holds.
  int rust_ipc_claim_frame(const rust_ipc_session_t *session, std::uint64_t *id, std::uint64_t *qpc);
  // Null before the first frame setup; has a reference for the caller, the handle doesn't
  ID3D11Texture2D *rust_ipc_get_texture(const rust_ipc_session_t *session, void **handle);

  // Outlives the session; null without a texture
  const rust_ipc_record_t *rust_ipc_get_record(const rust_ipc_session_t *session);
  void rust_ipc_free_record(const rust_ipc_record_t *record);
  // Frame IDs start again with each generation
  std::uint64_t rust_ipc_get_record_generation(const rust_ipc_record_t *record);
  // Which frame the shared texture holds, for a reader that holds its keyed mutex
  bool rust_ipc_read_record(const rust_ipc_record_t *record, std::uint64_t *id, std::uint64_t *qpc);

  // DXGI capture is preferred for a while after a switch to or from a secure desktop
  bool rust_ipc_is_desktop_switch_recent();
  void rust_ipc_note_desktop_switch();
  bool rust_ipc_is_secure_desktop();

  struct rust_frame_push_t;
  // For one capture thread. Null unless the driver pushed a first frame within 2 s.
  rust_frame_push_t *rust_frame_push_start(ID3D11Device *device, ID3D11DeviceContext *context, const rust_frame_push_target_t *target, const wchar_t *control_device_path);
  void rust_frame_push_free(rust_frame_push_t *session);
  enum rust_frame_push_status_e : int {
    RUST_FRAME_PUSH_FRAME,
    RUST_FRAME_PUSH_NO_FRAME,
    RUST_FRAME_PUSH_LOST,
  };
  // The texture, with a reference for the caller, holds the frame until the next call
  rust_frame_push_status_e rust_frame_push_get_frame(rust_frame_push_t *session, std::uint32_t timeout_ms, ID3D11Texture2D **texture, std::uint64_t *acquired_qpc);
}
