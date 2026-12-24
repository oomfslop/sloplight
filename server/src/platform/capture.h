/**
 * @file src/platform/capture.h
 * @brief The result of a capture step, independent of video and host services.
 */
#pragma once

namespace platf {
  enum class capture_e : int {
    ok,  ///< Success
    reinit,  ///< Need to reinitialize
    timeout,  ///< Timeout
    interrupted,  ///< Capture was interrupted
    error  ///< Error
  };
}  // namespace platf
