#pragma once

namespace amf::lifecycle {
  enum class initialization_failure_e {
    none,
    encoder_create,
    encoder_init,
    unsupported_format,
    device_or_capture,
    conversion,
  };
}  // namespace amf::lifecycle
