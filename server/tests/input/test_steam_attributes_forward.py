#!/usr/bin/env python3
"""Compile the production Steam Controller attribute relay with fake driver and slot boundaries.

The input handling hands decoded, sanitised attributes of a controller announced as LI_CTYPE_STEAM
with LI_CCAP_STEAM_ATTRIBUTES to the platform; the VHF backend maps them to the driver call, treats
ERROR_REVISION_MISMATCH as an old driver and logs the rest. The relay and the policy are the
production functions; only the driver client, the slot table and the log are faked. Requires the
moonlight-common-c and libvirtualgamepad submodules. --baseline reads HEAD.
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
DRIVER = ROOT / 'third-party/libvirtualgamepad'
WARNING = 'Do not start a Steam Controller firmware update from Steam while streaming'


def read(name):
    return (subprocess.check_output(['git', 'show', 'HEAD:' + name], cwd=ROOT, text=True)
            if '--baseline' in sys.argv else (ROOT / name).read_text(encoding='utf-8'))


def block(text, marker):
    start = text.index(marker)
    pos = text.index('{', start)
    depth = 1
    end = pos + 1
    while depth:
        depth += (text[end] == '{') - (text[end] == '}')
        end += 1
    return text[start:end]


def struct(text, name):
    return block(text, f'  struct {name} {{') + ';\n'


common = read('src/platform/common.h')
vhf = read('src/platform/windows/vhf_gamepad.cpp')
client_h = (DRIVER / 'include/libvirtualgamepad/client.h').read_text(encoding='utf-8')

platf_types = ''.join(struct(common, n) for n in ('gamepad_id_t', 'gamepad_arrival_t', 'steam_controller_attributes_t'))
lvg_attrs = block(client_h, 'struct steam_controller_attributes {') + ';\n'
relay = block(vhf, '  void vhf_gamepad_t::attributes(').replace('vhf_gamepad_t::', '')
code = r'''
#include <algorithm>
#include <array>
#include <atomic>
#include <bit>
#include <bitset>
#include <cstdint>
#include <cstring>
#include <iostream>
#include <iterator>
#include <memory>
#include <optional>
#include <shared_mutex>
#include <sstream>
#include <string>
#include <string_view>
#include <vector>
#include "src/steam_controller_protocol.h"
#include "src/platform/windows/vhf_gamepad_policy.h"
@LVG_ATTRS@
using namespace std::literals;

struct log_entry_t { std::string level, text; };
std::vector<log_entry_t> logs;
struct log_sink_t {
  std::string level; std::ostringstream text;
  ~log_sink_t() { logs.push_back({level, text.str()}); }
  template<class T> log_sink_t &operator<<(const T &v) { text << v; return *this; }
};
#define BOOST_LOG(level) log_sink_t{#level}
namespace util {
  struct hex_t { std::string value; std::string to_string_view() const { return value; } };
  template<class T> hex_t hex(T v) { std::ostringstream s; s << std::hex << (unsigned long long) v; return {s.str()}; }
  namespace endian { template<class T> T little(T v) { static_assert(std::endian::native == std::endian::little); return v; } }
}
namespace config { struct { bool controller = true; } input; }
constexpr int MAX_GAMEPADS = 16;

namespace platf {
@PLATF_TYPES@
  // The slot table and driver client vhf_gamepad_t::attributes() runs against.
  struct slot_t {
    bool active {}; lvg::profile profile {}; std::uint16_t client_capabilities {};
    // The relay keeps the last attributes per slot for replay after a device-removal recovery.
    std::optional<lvg::steam_controller_attributes> steam_attributes;
  };
  struct driver_call_t { std::uint32_t controller_id; lvg::steam_controller_attributes attributes; };
  struct fake_client_t {
    DWORD status = ERROR_SUCCESS;
    std::vector<driver_call_t> calls;
    DWORD set_steam_controller_attributes(std::uint32_t id, const lvg::steam_controller_attributes &a) { calls.push_back({id, a}); return status; }
  };
  // No device-removal recovery is ever pending here: every relay reaches the driver client.
  struct recovery_t { bool pending() const { return false; } };
  struct impl_t {
    std::shared_mutex lifetime; std::array<slot_t, MAX_GAMEPADS> slots; fake_client_t client;
    recovery_t recovery;
    void observe_status(DWORD) {}
  };
  impl_t impl_storage; impl_t *impl = &impl_storage;
@RELAY@
}
platf::steam_controller_attributes_t attributes(int id) {
  platf::steam_controller_attributes_t a {};
  a.id = {id, static_cast<std::uint8_t>(id)}; a.transport = LI_SCATTR_TRANSPORT_BLE; a.valid_mask = 0xFF;
  a.firmware_build_time = 0x6A4D85E3; a.bootloader_build_time = 0x68D2F92E; a.board_revision = 0x4A; a.capabilities = 3;
  a.radio_firmware_build_time = 0x6A4D0000;
  std::memcpy(a.build_id.data(), "26e1f7ef1955", 13);
  std::memcpy(a.unit_serial.data(), "FXA?Q?7", 8);
  std::memcpy(a.board_serial.data(), "MXA0123456789AB", 16);
  return a;
}
int main() {
  int failures = 0;
  auto check = [&](bool ok, const char *msg) { std::cout << (ok ? "PASS " : "FAIL ") << msg << '\n'; failures += !ok; };
  auto count_logs = [&](const char *level, const char *needle) {
    int n = 0; for (auto &l : logs) if (l.level == level && l.text.find(needle) != std::string::npos) ++n; return n;
  };
  auto reset = [&] { logs.clear(); platf::impl->client.calls.clear(); platf::impl->client.status = ERROR_SUCCESS;
                     for (auto &s : platf::impl->slots) s = {}; };

  reset();
  platf::impl->slots[2] = {true, lvg::profile::steam_controller, LI_CCAP_STEAM_ATTRIBUTES};
  platf::attributes(2, attributes(2));
  bool relayed = platf::impl->client.calls.size() == 1 && platf::impl->client.calls[0].controller_id == 2 &&
                 platf::impl->client.calls[0].attributes.flags == 0xCF && platf::impl->client.calls[0].attributes.firmware_build_time == 0x6A4D85E3 &&
                 platf::impl->client.calls[0].attributes.board_revision == 0x4A &&
                 std::string(platf::impl->client.calls[0].attributes.build_id) == "26e1f7ef1955" &&
                 std::string(platf::impl->client.calls[0].attributes.unit_serial) == "FXA?Q?7" &&
                 std::string(platf::impl->client.calls[0].attributes.board_serial) == "MXA0123456789AB";
  check(relayed, "the VHF slot hands the driver the six fields it takes, flags straight through, radio/dongle times left out");
  check(count_logs("info", "real controller firmware build 2026-07-07 23:04:03 UTC (0x6a4d85e3), bootloader 2025-09-23 19:46:54 UTC (0x68d2f92e), board rev 74, build id 26e1f7ef1955, serial FXA?Q?7, via ble, radio firmware build") == 1,
        "one info line names the real controller's firmware build, bootloader, board, build id, serial and transport");
  check(count_logs("warning", "") == 0, "a successful apply warns about nothing");
  platf::attributes(2, attributes(2));
  check(platf::impl->client.calls.size() == 2, "a repeated packet for a live slot is relayed again");

  // Old driver: one info line, no warning, nothing else changes.
  reset();
  platf::impl->slots[2] = {true, lvg::profile::steam_controller, LI_CCAP_STEAM_ATTRIBUTES};
  platf::impl->client.status = ERROR_REVISION_MISMATCH;
  platf::attributes(2, attributes(2));
  check(platf::impl->client.calls.size() == 1 && count_logs("info", "driver predates firmware attributes") == 1 && count_logs("warning", "") == 0,
        "ERROR_REVISION_MISMATCH is one info line (the driver predates the call) and no warning");
  platf::impl->client.status = ERROR_NOT_FOUND;
  platf::attributes(2, attributes(2));
  check(count_logs("warning", "couldn't apply the real controller's firmware attributes") == 1, "any other driver error is a warning");

  // The VHF layer gates on its own slot state too (a slot can change hands between threads).
  reset();
  platf::steam_controller_attributes_t direct {}; direct.id = {5, 5}; direct.valid_mask = 0xFF;
  platf::impl->slots[5] = {true, lvg::profile::dualsense, LI_CCAP_STEAM_ATTRIBUTES};
  platf::attributes(5, direct);
  platf::impl->slots[5] = {true, lvg::profile::steam_controller, 0};
  platf::attributes(5, direct);
  platf::impl->slots[5] = {false, lvg::profile::steam_controller, LI_CCAP_STEAM_ATTRIBUTES};
  platf::attributes(5, direct);
  platf::attributes(-1, direct); platf::attributes(MAX_GAMEPADS, direct);
  check(platf::impl->client.calls.empty(), "the VHF slot never calls the driver for another profile, a client without the capability, an inactive slot or a bad index");
  return failures != 0;
}
'''.replace('@PLATF_TYPES@', platf_types).replace('@RELAY@', relay)
code = code.replace('@LVG_ATTRS@', 'namespace lvg {\n' + lvg_attrs + '}\n')

# The user-facing warning is one sentence everywhere it appears.
for name in ('src/platform/windows/vhf_gamepad.cpp', 'docs/configuration.md', 'docs/steam_controller.md',
             'src_assets/common/assets/web/public/assets/locale/en.json',
             'src_assets/common/assets/web-legacy/public/assets/locale/en.json'):
    present = WARNING in read(name)
    print(('PASS ' if present else 'FAIL ') + f'firmware-update warning present in {name}')
    if not present:
        raise SystemExit(1)

with tempfile.TemporaryDirectory(prefix='steam-attrs-') as directory:
    work = Path(directory)
    (work / 'windows.h').write_text('#pragma once\n#include <cstdint>\nusing DWORD=std::uint32_t;\nstruct GUID {std::uint32_t Data1; std::uint16_t Data2,Data3; std::uint8_t Data4[8];};\n'
                                    'constexpr DWORD ERROR_SUCCESS=0, ERROR_NOT_FOUND=1168, ERROR_REVISION_MISMATCH=1306;\n')
    (work / 'winioctl.h').write_text('#pragma once\n#define FILE_DEVICE_UNKNOWN 0x22\n#define METHOD_BUFFERED 0\n#define FILE_READ_DATA 1\n#define FILE_WRITE_DATA 2\n#define CTL_CODE(d,f,m,a) (((d)<<16)|((a)<<14)|((f)<<2)|(m))\n')
    (work / 'test.cpp').write_text(code)
    subprocess.run(['g++', '-std=c++20', '-g', '-fsanitize=address,undefined', '-fno-omit-frame-pointer',
                    f'-I{work}', f'-I{ROOT}', f'-I{ROOT / "third-party"}', f'-I{DRIVER / "include"}',
                    str(work / 'test.cpp'), str(ROOT / 'src/platform/windows/vhf_gamepad_policy.cpp'),
                    '-o', str(work / 'test')], check=True)
    result = subprocess.run([str(work / 'test')], capture_output=True, text=True, env=dict(os.environ, ASAN_OPTIONS='detect_leaks=0'))
    print(result.stdout, end='')
    if result.returncode:
        print(result.stderr[:4000], file=sys.stderr)
    raise SystemExit(result.returncode)
