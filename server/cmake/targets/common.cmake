# common target definitions
# this file will also load platform specific macros

# The server in the build folder
if(WIN32)
    set(SUNSHINE_EXECUTABLE "${CMAKE_BINARY_DIR}/sunshine.exe")
elseif(SUNSHINE_BUILD_HOMEBREW AND APPLE)
    set(SUNSHINE_EXECUTABLE "${CMAKE_BINARY_DIR}/sunshine")
elseif(APPLE)
    set(SUNSHINE_APP "${CMAKE_BINARY_DIR}/${CMAKE_PROJECT_NAME}.app")
    set(SUNSHINE_EXECUTABLE "${SUNSHINE_APP}/Contents/MacOS/${CMAKE_PROJECT_NAME}")
else()
    set(SUNSHINE_EXECUTABLE "${CMAKE_BINARY_DIR}/vibeshine")
endif()
if(NOT WIN32 AND NOT SUNSHINE_BUILD_STEAMOS)
    set(SUNSHINE_EXECUTABLE_LINK "${SUNSHINE_EXECUTABLE}")
    string(APPEND SUNSHINE_EXECUTABLE "-${PROJECT_VERSION}")
endif()

include(${CMAKE_MODULE_PATH}/targets/web.cmake)
include(${CMAKE_MODULE_PATH}/targets/rust.cmake)

# platform specific target definitions
if(WIN32)
    include(${CMAKE_MODULE_PATH}/targets/windows.cmake)
elseif(APPLE AND NOT SUNSHINE_BUILD_HOMEBREW)
    include(${CMAKE_MODULE_PATH}/targets/macos.cmake)
endif()
