/**
 * @file src/platform/common.h
 * @brief Declarations for common platform specific utilities.
 */
#pragma once

// standard includes
#include <algorithm>
#include <array>
#include <atomic>
#include <bitset>
#include <chrono>
#include <cstdint>
#include <filesystem>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <thread>
#include <vector>

// lib includes
#include <boost/asio/ip/address.hpp>
#include <boost/core/noncopyable.hpp>
#ifndef _WIN32
  #include <boost/asio.hpp>
#endif

// local includes
#include "src/controller_speaker_pcm.h"
#include "src/rust.h"
#include "src/logging.h"
#include "src/thread_safe.h"
#include "src/utility.h"

extern "C" {
#include <moonlight-common-c/src/Limelight.h>
}
#include "src/steam_controller_protocol.h"

using namespace std::literals;

struct sockaddr;

namespace platf {
  // Limited by bits in activeGamepadMask
  constexpr auto MAX_GAMEPADS = 16;

  constexpr std::uint32_t DPAD_UP = 0x0001;
  constexpr std::uint32_t DPAD_DOWN = 0x0002;
  constexpr std::uint32_t DPAD_LEFT = 0x0004;
  constexpr std::uint32_t DPAD_RIGHT = 0x0008;
  constexpr std::uint32_t START = 0x0010;
  constexpr std::uint32_t BACK = 0x0020;
  constexpr std::uint32_t LEFT_STICK = 0x0040;
  constexpr std::uint32_t RIGHT_STICK = 0x0080;
  constexpr std::uint32_t LEFT_BUTTON = 0x0100;
  constexpr std::uint32_t RIGHT_BUTTON = 0x0200;
  constexpr std::uint32_t HOME = 0x0400;
  constexpr std::uint32_t A = 0x1000;
  constexpr std::uint32_t B = 0x2000;
  constexpr std::uint32_t X = 0x4000;
  constexpr std::uint32_t Y = 0x8000;
  constexpr std::uint32_t PADDLE1 = 0x010000;
  constexpr std::uint32_t PADDLE2 = 0x020000;
  constexpr std::uint32_t PADDLE3 = 0x040000;
  constexpr std::uint32_t PADDLE4 = 0x080000;
  constexpr std::uint32_t TOUCHPAD_BUTTON = 0x100000;
  constexpr std::uint32_t MISC_BUTTON = 0x200000;

  struct supported_gamepad_t {
    std::string name;
    bool is_enabled;
    std::string reason_disabled;
  };

  enum class gamepad_feedback_e {
    rumble,  ///< Rumble
    rumble_triggers,  ///< Rumble triggers
    set_motion_event_state,  ///< Set motion event state
    set_rgb_led,  ///< Set RGB LED
    set_adaptive_triggers,  ///< Set adaptive triggers
    haptics_pcm,  ///< 5 ms of 48 kHz S16LE stereo actuator samples
    steam_haptic,  ///< A Steam Controller (2026) haptic output report, verbatim (Vibeshine extension)
    steam_settings,  ///< A Steam Controller (2026) settings write, verbatim (Vibeshine extension)
    speaker_pcm,  ///< Independent 5 ms controller speaker samples
  };

  struct gamepad_feedback_msg_t {
    static gamepad_feedback_msg_t make_rumble(std::uint16_t id, std::uint16_t lowfreq, std::uint16_t highfreq) {
      gamepad_feedback_msg_t msg;
      msg.type = gamepad_feedback_e::rumble;
      msg.id = id;
      msg.data.rumble = {lowfreq, highfreq};
      return msg;
    }

    static gamepad_feedback_msg_t make_rumble_triggers(std::uint16_t id, std::uint16_t left, std::uint16_t right) {
      gamepad_feedback_msg_t msg;
      msg.type = gamepad_feedback_e::rumble_triggers;
      msg.id = id;
      msg.data.rumble_triggers = {left, right};
      return msg;
    }

    static gamepad_feedback_msg_t make_motion_event_state(std::uint16_t id, std::uint8_t motion_type, std::uint16_t report_rate) {
      gamepad_feedback_msg_t msg;
      msg.type = gamepad_feedback_e::set_motion_event_state;
      msg.id = id;
      msg.data.motion_event_state.motion_type = motion_type;
      msg.data.motion_event_state.report_rate = report_rate;
      return msg;
    }

    static gamepad_feedback_msg_t make_rgb_led(std::uint16_t id, std::uint8_t r, std::uint8_t g, std::uint8_t b) {
      gamepad_feedback_msg_t msg;
      msg.type = gamepad_feedback_e::set_rgb_led;
      msg.id = id;
      msg.data.rgb_led = {r, g, b};
      return msg;
    }

    static gamepad_feedback_msg_t make_adaptive_triggers(std::uint16_t id, uint8_t event_flags, uint8_t type_left, uint8_t type_right, const std::array<uint8_t, 10> &left, const std::array<uint8_t, 10> &right) {
      gamepad_feedback_msg_t msg;
      msg.type = gamepad_feedback_e::set_adaptive_triggers;
      msg.id = id;
      msg.data.adaptive_triggers = {.event_flags = event_flags, .type_left = type_left, .type_right = type_right, .left = left, .right = right};
      return msg;
    }

    /**
     * @brief A Steam Controller (2026) haptic output report for a client that has the real pads.
     * @param length Bytes of `report` that carry the controller's report, its id included.
     * @param report The report as the host wrote it: 0x80 rumble, 0x81 pulse, 0x82 command, ...
     */
    static gamepad_feedback_msg_t make_steam_haptic(std::uint16_t id, std::uint8_t length, const std::array<std::uint8_t, 12> &report) {
      gamepad_feedback_msg_t msg;
      msg.type = gamepad_feedback_e::steam_haptic;
      msg.id = id;
      msg.data.steam_haptic.length = length;
      msg.data.steam_haptic.report = report;
      return msg;
    }

    /**
     * @brief A Steam Controller (2026) settings write for a client that drives the real controller.
     * @param command 0x87 SET_SETTINGS_VALUES (1..9 triples) or 0x8E LOAD_DEFAULT_SETTINGS (none).
     * @param count Triples valid in `triples`.
     * @param triples `(id, lo, hi)` triples as Steam wrote them.
     */
    static gamepad_feedback_msg_t make_steam_settings(std::uint16_t id, std::uint8_t command, std::uint8_t count, const std::array<std::uint8_t, 27> &triples) {
      gamepad_feedback_msg_t msg;
      msg.type = gamepad_feedback_e::steam_settings;
      msg.id = id;
      msg.data.steam_settings.command = command;
      msg.data.steam_settings.count = count;
      msg.data.steam_settings.triples = triples;
      return msg;
    }

    gamepad_feedback_e type;
    std::uint16_t id;
    // Internal provenance for bounded host-side ViGEm send-result diagnostics.
    bool from_vigem {false};
    // Invalidated on detach/rebind/reset, including messages already popped.
    std::weak_ptr<controller_speaker_pcm::producer_epoch> speaker_epoch;

    union {
      controller_speaker_pcm::block speaker;

      struct {
        std::uint32_t sequence;
        std::array<std::uint8_t, 960> samples;
      } haptics;
      struct {
        std::uint16_t lowfreq;
        std::uint16_t highfreq;
      } rumble;

      struct {
        std::uint16_t left_trigger;
        std::uint16_t right_trigger;
      } rumble_triggers;

      struct {
        std::uint16_t report_rate;
        std::uint8_t motion_type;
      } motion_event_state;

      struct {
        std::uint8_t r;
        std::uint8_t g;
        std::uint8_t b;
      } rgb_led;

      struct {
        uint16_t controllerNumber;
        uint8_t event_flags;
        uint8_t type_left;
        uint8_t type_right;
        std::array<uint8_t, 10> left;
        std::array<uint8_t, 10> right;
      } adaptive_triggers;

      struct {
        std::uint8_t length;
        std::array<std::uint8_t, 12> report;
      } steam_haptic;

      struct {
        std::uint8_t command;
        std::uint8_t count;
        std::array<std::uint8_t, 27> triples;
      } steam_settings;
    } data;
  };

  using feedback_queue_t = safe::mail_raw_t::queue_t<gamepad_feedback_msg_t>;

  // The verbatim payloads above are sized by literal so the tests/input harnesses can slice
  // them standalone; the protocol header is the authority they must agree with.
  static_assert(sizeof(gamepad_feedback_msg_t::data.steam_haptic.report) == STEAM_HAPTIC_REPORT_MAX);
  static_assert(sizeof(gamepad_feedback_msg_t::data.steam_settings.triples) == STEAM_SETTINGS_PAYLOAD_SIZE);

  // Per controller: seven raw haptic states/stops plus eight conventional
  // state keys. Keep at most 32 ordinary events and 16 settings chunks, even
  // if state capacity is idle. Haptic bursts must not split a settings write.
  inline constexpr std::uint32_t GAMEPAD_FEEDBACK_QUEUE_CAPACITY = 256;

  // Return a stop key including both report family and actuator mask.
  // Keep families distinct: do not assume their hardware stop effects are interchangeable.
  inline unsigned steam_haptic_stop_key(const unsigned char *report, unsigned length) {
    if (length >= 10 && report[0] == 0x80 &&
            report[4] == 0 && report[5] == 0 && report[7] == 0 && report[8] == 0) {
        return (0x80u << 2) | 3;
    }
    if (length < 2 || report[1] > 2) return 0;
    if ((length >= 8 && report[0] == 0x81 &&
            ((report[2] == 0 && report[3] == 0) || (report[6] == 0 && report[7] == 0))) ||
            (length >= 4 && report[0] == 0x82 && report[2] == 0)) {
        return (static_cast<unsigned>(report[0]) << 2) | (report[1] == 2 ? 3 : 1u << report[1]);
    }
    return 0;
  }

  inline unsigned gamepad_feedback_state_key(const gamepad_feedback_msg_t &msg) {
    if (msg.id >= 16) return 0;
    unsigned subkey = 0;
    switch (msg.type) {
      case gamepad_feedback_e::rumble:
      case gamepad_feedback_e::rumble_triggers:
      case gamepad_feedback_e::set_rgb_led:
        break;
      case gamepad_feedback_e::set_motion_event_state:
        subkey = msg.data.motion_event_state.motion_type;
        if (subkey != 1 && subkey != 2) return 0;
        break;
      case gamepad_feedback_e::set_adaptive_triggers:
        subkey = msg.data.adaptive_triggers.event_flags & 0x0c;
        if (subkey == 0) return 0;
        break;
      case gamepad_feedback_e::steam_haptic: {
        const auto &h = msg.data.steam_haptic;
        // Periodic 0x80 is state even when nonzero; pulse/command starts are events.
        subkey = h.length >= 10 && h.report[0] == 0x80 ? (0x80u << 2) | 3 :
            steam_haptic_stop_key(h.report.data(), h.length);
        if (subkey == 0) return 0;
        break;
      }
      default: return 0;
    }
    return ((static_cast<unsigned>(msg.type) + 1) << 16) | subkey;
  }

  inline bool raise_gamepad_feedback(safe::queue_t<gamepad_feedback_msg_t> &queue, gamepad_feedback_msg_t msg) {
    const auto key = gamepad_feedback_state_key(msg);
    const auto id = msg.id;
    return queue.raise_latest_classed(std::move(msg), [key, id](const auto &pending) {
      return key != 0 && pending.id == id && gamepad_feedback_state_key(pending) == key;
    }, [](const auto &pending) { return gamepad_feedback_state_key(pending) != 0; }, 32,
      [](const auto &pending) { return pending.type == gamepad_feedback_e::steam_settings; }, 16);
  }

  // Dimensions for touchscreen input
  struct touch_port_t {
    int offset_x, offset_y;
    int width, height;
    int logical_width, logical_height;
    std::string output_name; // Compositor connector for native touch association.
  };

  // These values must match Limelight-internal.h's SS_FF_* constants!
  namespace platform_caps {
    typedef uint32_t caps_t;

    constexpr caps_t pen_touch = 0x01;  // Pen and touch events
    constexpr caps_t controller_touch = 0x02;  // Controller touch events
    constexpr caps_t trackpad = 0x10;  // Precision touchpad contacts (Sloplight)
    constexpr caps_t client_key_repeat = 0x08;  // Key repeats paced by the client (Sloplight)
  };  // namespace platform_caps

  struct gamepad_state_t {
    std::uint32_t buttonFlags;
    std::uint8_t lt;
    std::uint8_t rt;
    std::int16_t lsX;
    std::int16_t lsY;
    std::int16_t rsX;
    std::int16_t rsY;
  };

  struct gamepad_id_t {
    // The global index is used when looking up gamepads in the platform's
    // gamepad array. It identifies gamepads uniquely among all clients.
    int globalIndex;

    // The client-relative index is the controller number as reported by the
    // client. It must be used when communicating back to the client via
    // the input feedback queue.
    std::uint8_t clientRelativeIndex;
  };

  struct gamepad_arrival_t {
    std::uint8_t type;
    std::uint16_t capabilities;
    std::uint32_t supportedButtons;
    bool persist_after_disconnect = false;
    std::uint64_t speaker_owner = 0;
  };

  struct gamepad_touch_t {
    gamepad_id_t id;
    std::uint8_t eventType;
    std::uint32_t pointerId;
    float x;
    float y;
    float pressure;
    // Which physical touchpad the event belongs to (LI_CCAP_DUAL_TOUCHPAD clients send 0 and 1;
    // everything else sends 0). Backends with a single pad ignore it.
    std::uint8_t touchpadIndex;
  };

  struct gamepad_motion_t {
    gamepad_id_t id;
    std::uint8_t motionType;

    // Accel: m/s^2
    // Gyro: deg/s
    float x;
    float y;
    float z;
  };

  struct gamepad_battery_t {
    gamepad_id_t id;
    std::uint8_t state;
    std::uint8_t percentage;
  };

  /**
   * @brief The real Steam Controller's firmware attributes, relayed by the client for a virtual one.
   * @details `valid_mask` holds the client's `LI_SCATTR_*` bits: a field means something only when
   *          its bit is set. The strings are printable ASCII and NUL terminated.
   */
  struct steam_controller_attributes_t {
    gamepad_id_t id;
    std::uint8_t transport;  ///< LI_SCATTR_TRANSPORT_* (informational)
    std::uint8_t valid_mask;  ///< LI_SCATTR_* bits
    std::uint32_t firmware_build_time;  ///< unix seconds
    std::uint32_t bootloader_build_time;  ///< unix seconds
    std::uint32_t board_revision;
    std::uint32_t capabilities;
    std::uint32_t radio_firmware_build_time;  ///< unix seconds, 0 when absent
    std::uint32_t dongle_firmware_build_time;  ///< unix seconds, 0 when absent (puck only)
    std::array<char, 16> build_id;
    std::array<char, 16> unit_serial;
    std::array<char, 16> board_serial;
  };

  struct touch_input_t {
    std::uint8_t eventType;
    std::uint16_t rotation;  // Degrees (0..360) or LI_ROT_UNKNOWN
    std::uint32_t pointerId;
    float x;
    float y;
    float pressureOrDistance;  // Distance for hover and pressure for contact
    float contactAreaMajor;
    float contactAreaMinor;
  };

  /** Every finger on the client's touchpad (none: all lifted) */
  struct trackpad_input_t {
    struct contact_t {
      std::uint32_t id;
      float x, y;  ///< 0..1 across and down the touchpad
    };

    std::uint8_t count = 0;
    contact_t contacts[5] {};
    float width = 0, height = 0;  ///< the touchpad's size, in millimeters
    std::uint32_t timestamp = 0;  ///< when the fingers were there, client ms (any base); 0: unknown
  };

  struct pen_input_t {
    std::uint8_t eventType;
    std::uint8_t toolType;
    std::uint8_t penButtons;
    std::uint8_t tilt;  // Degrees (0..90) or LI_TILT_UNKNOWN
    std::uint16_t rotation;  // Degrees (0..360) or LI_ROT_UNKNOWN
    float x;
    float y;
    float pressureOrDistance;  // Distance for hover and pressure for contact
    float contactAreaMajor;
    float contactAreaMinor;
  };

  class deinit_t {
  public:
    virtual ~deinit_t() = default;
  };

  void freeInput(void *);

  using input_t = util::safe_ptr<void, freeInput>;

  std::filesystem::path appdata();

  std::string get_mac_address(const std::string_view &address);

  std::string from_sockaddr(const sockaddr *const);
  std::pair<std::uint16_t, std::string> from_sockaddr_ex(const sockaddr *const);

  enum class thread_priority_e : int {
    low,  ///< Low priority
    normal,  ///< Normal priority
    high,  ///< High priority
    critical  ///< Critical priority
  };
  void adjust_thread_priority(thread_priority_e priority);

  /**
   * @brief Name the current thread for use with development tools.
   * @note On Linux this will be truncated after 15 characters.
   */
  void set_thread_name(const std::string &name);

  void restart();

  /**
   * @brief Set an environment variable.
   * @param name The name of the environment variable.
   * @param value The value to set the environment variable to.
   * @return 0 on success, non-zero on failure.
   */
  int set_env(const std::string &name, const std::string &value);

  /**
   * @brief Unset an environment variable.
   * @param name The name of the environment variable.
   * @return 0 on success, non-zero on failure.
   */
  int unset_env(const std::string &name);

  /**
   * @brief Open a url in the default web browser.
   * @param url The url to open.
   */
  void open_url(const std::string &url);

  input_t input();
  /**
   * @brief Get the current mouse position on screen
   * @param input The input_t instance to use.
   * @return Screen coordinates of the mouse.
   * @examples
   * auto [x, y] = get_mouse_loc(input);
   * @examples_end
   */
  util::point_t get_mouse_loc(input_t &input);
  void move_mouse(input_t &input, int deltaX, int deltaY);
  void abs_mouse(input_t &input, const touch_port_t &touch_port, float x, float y);
  void button_mouse(input_t &input, int button, bool release);
  void scroll(input_t &input, int distance);
  void hscroll(input_t &input, int distance);
  void keyboard_update(input_t &input, uint16_t modcode, bool release, uint8_t flags);
  void gamepad_update(input_t &input, int nr, const gamepad_state_t &gamepad_state);
  void unicode(input_t &input, char *utf8, int size);

  typedef deinit_t client_input_t;

  /**
   * @brief Allocate a context to store per-client input data.
   * @param input The global input context.
   * @return A unique pointer to a per-client input data context.
   */
  std::unique_ptr<client_input_t> allocate_client_input_context(input_t &input);

  /**
   * @brief Send a touch event to the OS.
   * @param input The client-specific input context.
   * @param touch_port The current viewport for translating to screen coordinates.
   * @param touch The touch event.
   */
  void touch_update(client_input_t *input, const touch_port_t &touch_port, const touch_input_t &touch);

  /**
   * @brief Send a frame of precision touchpad contacts to the OS: it pans,
   *        zooms and coasts as with its own touchpad.
   * @param input The client-specific input context.
   * @param trackpad The contacts.
   */
  void trackpad_update(client_input_t *input, const trackpad_input_t &trackpad);

  /**
   * @brief Send a pen event to the OS.
   * @param input The client-specific input context.
   * @param touch_port The current viewport for translating to screen coordinates.
   * @param pen The pen event.
   */
  void pen_update(client_input_t *input, const touch_port_t &touch_port, const pen_input_t &pen);

  /**
   * @brief Send a gamepad touch event to the OS.
   * @param input The global input context.
   * @param touch The touch event.
   */
  void gamepad_touch(input_t &input, const gamepad_touch_t &touch);

  /**
   * @brief Send a gamepad motion event to the OS.
   * @param input The global input context.
   * @param motion The motion event.
   */
  void gamepad_motion(input_t &input, const gamepad_motion_t &motion);

  /**
   * @brief Send a gamepad battery event to the OS.
   * @param input The global input context.
   * @param battery The battery event.
   */
  void gamepad_battery(input_t &input, const gamepad_battery_t &battery);

  /**
   * @brief Hands the real Steam Controller's firmware attributes to the virtual controller.
   * @details Only a backend that presents a Steam Controller has a use for them (Steam then sees
   *          the real firmware build instead of the virtual device's defaults); every other
   *          backend ignores the call.
   * @param input The global input context.
   * @param attributes The attributes, decoded and sanitised by the input layer.
   */
  void gamepad_attributes(input_t &input, const steam_controller_attributes_t &attributes);

  /**
   * @brief Create a new virtual gamepad.
   * @param input The global input context.
   * @param id The gamepad ID.
   * @param metadata Controller metadata from client (empty if none provided).
   * @param feedback_queue The queue for posting messages back to the client.
   * @return 0 on success.
   */
  int alloc_gamepad(input_t &input, const gamepad_id_t &id, const gamepad_arrival_t &metadata, feedback_queue_t feedback_queue);
  void free_gamepad(input_t &input, int nr);

  /**
   * @brief Get the supported platform capabilities to advertise to the client.
   * @return Capability flags.
   */
  platform_caps::caps_t get_capabilities();

  inline constexpr std::string_view SERVICE_NAME = "Sunshine";

  [[nodiscard]] std::unique_ptr<deinit_t> init();

  /**
   * @brief Returns the current computer name in UTF-8.
   * @return Computer name or a placeholder upon failure.
   */
  std::string get_host_name();

  /**
   * @brief Gets the supported gamepads for this platform backend.
   * @details This may be called prior to `platf::input()`!
   * @param input Pointer to the platform's `input_t` or `nullptr`.
   * @return Vector of gamepad options and status.
   */
  std::vector<supported_gamepad_t> &supported_gamepads(input_t *input);

  struct high_precision_timer: private boost::noncopyable {
    virtual ~high_precision_timer() = default;

    /**
     * @brief Sleep for the duration
     * @param duration Sleep duration
     */
    virtual void sleep_for(const std::chrono::nanoseconds &duration) = 0;

    /**
     * @brief Check if platform-specific timer backend has been initialized successfully
     * @return `true` on success, `false` on error
     */
    virtual operator bool() = 0;
  };

  /**
   * @brief Create platform-specific timer capable of high-precision sleep
   * @return A unique pointer to timer
   */
  std::unique_ptr<high_precision_timer> create_high_precision_timer();
}  // namespace platf
