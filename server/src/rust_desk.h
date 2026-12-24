/**
 * @file src/rust_desk.h
 * @brief The desk (app-window streaming) in crates/server: one private virtual display per client
 *        that mirrors the client's screen. Windows only.
 */
#pragma once

#include "rust.h"

struct _GUID;
struct ID3D11Device;
struct ID3D11DeviceContext;
struct ID3D11Texture2D;

extern "C" {
  struct rust_desk_platform_t {
    std::uint32_t (*get_video_clock)();  ///< now on the frames' RTP clock
    int (*resize_streams)(rust_str_t client, int w, int h);  ///< retunes the client's running desk streams, returns how many
    bool (*sudovda_ready)();
    bool (*supports_any_resolution)();  ///< the Sunshine driver makes displays of any size
    bool (*ensure_driver_ready)();
    // Calls take when it created one, with null for the names it doesn't know
    void (*create_display)(bool sudovda, const char *id, const char *label, std::uint32_t width, std::uint32_t height, std::uint32_t fps, const _GUID *guid, bool any_resolution, void *context, void (*take)(void *context, const char *display_name, const char *monitor_path));
    bool (*remove_display)(bool sudovda, const _GUID *guid);
  };

  // Before the servers start
  void rust_desk_init(const rust_desk_platform_t *platform);

  struct rust_desk_options_t {
    int background_qp;  ///< added to background windows' quantizer (0-20)
    bool efficient;  ///< a quality ceiling: fewer bits for the same picture
    bool quiet_idle;  ///< while nothing changes, a frame a second
    bool direct;  ///< the session streams the desk itself, not an atlas of its windows
  };

  // The options the client's desk was opened with, false without a desk
  bool rust_desk_get_options(rust_str_t client, rust_desk_options_t *options);
  // Where absolute pointer input for the client's desk session goes, relative to the virtual
  // desktop's origin; false without a desk
  bool rust_desk_get_input_origin(rust_str_t client, int *x, int *y);
  // Added to where absolute pointer input goes while a UAC prompt is up
  void rust_desk_get_pointer_shift(int *x, int *y);
  // The client's desk is open with no windows on it: its stream sends nothing while nothing changes
  bool rust_desk_is_standing_by(rust_str_t client);
  // A desk closes when its last stream ended and none started again for a while
  void rust_desk_start_session(rust_str_t client);
  void rust_desk_end_session(rust_str_t client);
  // Brings windows a previous run left on a desk display that is gone back onto the primary one
  void rust_desk_rescue_windows();
  // On shutdown, once no request can open a desk
  void rust_desk_release_work_areas();

  // The capture thread: puts earlier pixels in the parts of a desk atlas's frame held back.
  // texture is the frame just captured of the display at (x, y) w x h (virtual-desktop pixels).
  // The COM pointers are borrowed for the call.
  void rust_desk_hold_frame(ID3D11Device *device, ID3D11DeviceContext *context, ID3D11Texture2D *texture, int x, int y, int w, int h, int fps);
  // For the encoder: passes the background windows' cells as int[5] (x, y, w, h, qp delta) and
  // returns a number that changes when they do
  std::uint64_t rust_desk_get_background_cells(void *context, rust_write_bytes_t write);
}
