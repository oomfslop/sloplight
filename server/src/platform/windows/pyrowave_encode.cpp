/**
 * @file src/platform/windows/pyrowave_encode.cpp
 * @brief Tells whether PyroWave can encode on a GPU.
 */
#include <winsock2.h>  // Must precede Windows SDK headers that include windows.h.

#include "pyrowave_d3d11_core.h"
#include "src/platform/common.h"
#include "src/pyrowave_host.h"

namespace pyrowave::host {
  bool probe(const std::optional<platf::adapter_id_t> &adapter, std::string &detail) {
    if (adapter) {
      const LUID luid {.LowPart = adapter->low_part, .HighPart = adapter->high_part};
      return d3d11::probe(&luid, detail);
    }
    return d3d11::probe(nullptr, detail);
  }
}  // namespace pyrowave::host
