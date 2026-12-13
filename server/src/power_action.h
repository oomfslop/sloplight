/** Dedicated paired-client power controls; never a streaming application. */
#pragma once

namespace nvhttp::power_action {
  bool native_sleep_supported();
  bool native_sleep();
}  // namespace nvhttp::power_action
