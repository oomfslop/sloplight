include_guard(GLOBAL)

option(SUNSHINE_ENABLE_FRAME_PUSH_CAPTURE
        "Compile the experimental frame-push capture path (default off)"
        OFF)

set(SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR "" CACHE PATH "Path to libvirtualdisplay source")
# Windows must track the reviewed producer of its prebuilt driver. Linux
# can carry KWin changes while that Windows source and payload stay paired.
set(_libvirtualdisplay_submodule "third-party/libvirtualdisplay")
if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    set(_libvirtualdisplay_submodule "third-party/libvirtualdisplay-linux")
endif()

if(NOT SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR)
    if(EXISTS "${CMAKE_SOURCE_DIR}/${_libvirtualdisplay_submodule}/CMakeLists.txt")
        set(SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR "${CMAKE_SOURCE_DIR}/${_libvirtualdisplay_submodule}")
    elseif(EXISTS "${CMAKE_SOURCE_DIR}/../libvirtualdisplay/CMakeLists.txt")
        set(SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR "${CMAKE_SOURCE_DIR}/../libvirtualdisplay")
    endif()
endif()

if(NOT SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR OR
        NOT EXISTS "${SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR}/CMakeLists.txt")
    message(FATAL_ERROR
            "libvirtualdisplay source not found. Initialize ${_libvirtualdisplay_submodule} or set SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR.")
endif()

if(SUNSHINE_ENABLE_FRAME_PUSH_CAPTURE AND NOT WIN32)
    message(FATAL_ERROR "SUNSHINE_ENABLE_FRAME_PUSH_CAPTURE requires a Windows target.")
endif()

set(LIBVIRTUALDISPLAY_LINUX_ROOT "${SUNSHINE_LIBVIRTUALDISPLAY_SOURCE_DIR}/linux")

if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    set(LIBVIRTUALDISPLAY_LINUX_UAPI_INCLUDE_DIR
            "${LIBVIRTUALDISPLAY_LINUX_ROOT}/vibeshine-drm")
    if(NOT EXISTS "${LIBVIRTUALDISPLAY_LINUX_UAPI_INCLUDE_DIR}/vibeshine_drm_uapi.h")
        message(FATAL_ERROR
                "libvirtualdisplay DRM UAPI header not found: "
                "${LIBVIRTUALDISPLAY_LINUX_UAPI_INCLUDE_DIR}/vibeshine_drm_uapi.h")
    endif()

    add_library(sunshine_libvirtualdisplay_uapi INTERFACE)
    target_include_directories(sunshine_libvirtualdisplay_uapi SYSTEM INTERFACE
            "${LIBVIRTUALDISPLAY_LINUX_UAPI_INCLUDE_DIR}")
endif()
