/**
 * @file src/logging.cpp
 * @brief FFmpeg's log callback and the command line help.
 */
#include <iostream>

#include "logging.h"
#ifdef __linux__
  #include "platform/linux/maintenance_cli.h"
#endif

#ifdef SETUP_AV_LOGGING
extern "C" {
  #include <libavutil/log.h>
}
#endif

using namespace std::literals;

namespace logging {
#ifdef SETUP_AV_LOGGING
  void setup_av_logging(int min_log_level) {
    if (min_log_level >= 1) {
      av_log_set_level(AV_LOG_QUIET);
    } else {
      av_log_set_level(AV_LOG_DEBUG);
    }
    av_log_set_callback([](void *ptr, int level, const char *fmt, va_list vl) {
      static int print_prefix = 1;
      char buffer[1024];

      av_log_format_line(ptr, level, fmt, vl, buffer, sizeof(buffer), &print_prefix);
      if (level <= AV_LOG_ERROR) {
        // We print AV_LOG_FATAL at the error level. FFmpeg prints things as fatal that
        // are expected in some cases, such as lack of codec support or similar things.
        BOOST_LOG(error) << buffer;
      } else if (level <= AV_LOG_WARNING) {
        BOOST_LOG(warning) << buffer;
      } else if (level <= AV_LOG_INFO) {
        BOOST_LOG(info) << buffer;
      } else if (level <= AV_LOG_VERBOSE) {
        // AV_LOG_VERBOSE is less verbose than AV_LOG_DEBUG
        BOOST_LOG(debug) << buffer;
      } else {
        BOOST_LOG(verbose) << buffer;
      }
    });
  }
#else
  void setup_av_logging(int) {
    // no-op
  }
#endif

  void print_help(const char *name) {
#if defined(__linux__) && !defined(SUNSHINE_BUILD_STEAMOS)
    std::cout << platf::linux_cli::help << std::endl;
#endif
    std::cout
      << "Usage: "sv << name << " [options] [/path/to/configuration_file] [--cmd]"sv << std::endl
      << "    Any configurable option can be overwritten with: \"name=value\""sv << std::endl
      << std::endl
      << "    Note: The configuration will be created if it doesn't exist."sv << std::endl
      << std::endl
      << "    --help                    | print help"sv << std::endl
      << "    --creds username password | set user credentials for the Web manager"sv << std::endl
      << "    --pairing-recovery inspect INPUT | inspect copied pairing state without starting the host"sv << std::endl
      << "    --pairing-recovery prepare INPUT --expect-snapshot TOKEN --keep UUID [...] --output NEW_DIRECTORY"sv << std::endl
      << "    --auxiliary-recovery inspect INPUT | inspect zero-filled auxiliary snapshots without starting the host"sv << std::endl
      << "    --auxiliary-recovery prepare-reset INPUT --expect-snapshot TOKEN --accept-token-and-metadata-loss --confirm-separate-auxiliary-state --output NEW_DIRECTORY"sv << std::endl
      << "    --version                 | print the version of Vibeshine"sv << std::endl
      << std::endl
      << "    flags"sv << std::endl
      << "        -0 | Read PIN from stdin"sv << std::endl
      << "        -1 | Do not load previously saved state and do retain any state after shutdown"sv << std::endl
      << "           | Effectively starting as if for the first time without overwriting any pairings with your devices"sv << std::endl
      << "        -2 | Force replacement of headers in video stream"sv << std::endl
      << "        -p | Enable/Disable UPnP"sv << std::endl
      << std::endl;
  }
}  // namespace logging
