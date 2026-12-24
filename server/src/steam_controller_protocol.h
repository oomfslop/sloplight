/**
 * @file src/steam_controller_protocol.h
 * @brief The Steam Controller (2026) extensions to the Moonlight protocol, in one place.
 * @details Vibeshine and the jlobue10 moonlight-common-c fork (the Android client) share these
 *          values; the moonlight-common-c submodule pinned here predates them, so each one is
 *          defined here as a fallback. A future submodule bump that defines a name with another
 *          value fails the `static_assert` below instead of silently masking the fallback: the
 *          values are wire-visible and the client fork's Limelight.h is the reference.
 */
#pragma once

#include <moonlight-common-c/src/Input.h>
#include <moonlight-common-c/src/Limelight.h>

// A haptic output report (0x80 rumble, 0x81 pulse, 0x82 command, 0x83 LFO tone, 0x84 log
// sweep, 0x85 script) forwarded verbatim, id first, to a LI_CCAP_STEAM_HAPTIC client.
#ifndef STEAM_HAPTIC_REPORT_MAX
  #define STEAM_HAPTIC_REPORT_MAX 12
#endif
static_assert(STEAM_HAPTIC_REPORT_MAX == 12, "STEAM_HAPTIC_REPORT_MAX disagrees with the client fork");

// A settings write forwarded to a LI_CCAP_STEAM_SETTINGS client: SET_SETTINGS_VALUES with
// 1..9 (id, lo, hi) triples, or LOAD_DEFAULT_SETTINGS with none.
#ifndef STEAM_SETTINGS_PAYLOAD_SIZE
  #define STEAM_SETTINGS_PAYLOAD_SIZE 27
#endif
static_assert(STEAM_SETTINGS_PAYLOAD_SIZE == 27, "STEAM_SETTINGS_PAYLOAD_SIZE disagrees with the client fork");

// Control stream packet types carrying the two (Vibeshine protocol extension). The client
// fork keeps them in ControlStream.c's packetTypes[] table rather than a header, so these
// names are Vibeshine's; the asserts still catch a header that grows them with another value.
#ifndef STEAM_HAPTIC_PACKET_TYPE
  #define STEAM_HAPTIC_PACKET_TYPE 0x5504
#endif
static_assert(STEAM_HAPTIC_PACKET_TYPE == 0x5504, "STEAM_HAPTIC_PACKET_TYPE disagrees with the client fork");
#ifndef STEAM_SETTINGS_PACKET_TYPE
  #define STEAM_SETTINGS_PACKET_TYPE 0x5505
#endif
static_assert(STEAM_SETTINGS_PACKET_TYPE == 0x5505, "STEAM_SETTINGS_PACKET_TYPE disagrees with the client fork");
