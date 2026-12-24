/**
 * @file src/nvhttp.h
 * @brief Declarations for the nvhttp (GameStream) server.
 */
// macros
#pragma once

/**
 * @brief Contains all the functions and variables related to the nvhttp (GameStream) server.
 */
namespace nvhttp {

  // Registers what the app processes need
  void init_process();
  // Runs the GameStream servers until shutdown
  void start();

}  // namespace nvhttp
