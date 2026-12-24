#include "src/logging.h"

#include <iostream>

void rust_log_stop() {}

void rust_log_flush() {}

bool rust_log_is_enabled(int) {
  return true;
}

void rust_log_write(int, const char *text, std::size_t length) {
  std::cout.write(text, static_cast<std::streamsize>(length)) << std::endl;
}

void rust_log_init(int, const char *) {}
