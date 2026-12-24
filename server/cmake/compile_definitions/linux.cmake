# linux specific compile definitions

if(FREEBSD)
    add_compile_definitions(SUNSHINE_PLATFORM="freebsd")
else()
    add_compile_definitions(SUNSHINE_PLATFORM="linux")
endif()

# AppImage
if(SUNSHINE_BUILD_STEAMOS)
    list(APPEND SUNSHINE_DEFINITIONS SUNSHINE_BUILD_STEAMOS=1)
endif()
if(${SUNSHINE_BUILD_APPIMAGE})
    # use relative assets path for AppImage
    string(REPLACE "${CMAKE_INSTALL_PREFIX}" ".${CMAKE_INSTALL_PREFIX}" SUNSHINE_ASSETS_DIR_DEF ${SUNSHINE_ASSETS_DIR})
endif()

# cuda
if(SUNSHINE_REQUIRE_CUDA_PASCAL AND NOT SUNSHINE_ENABLE_CUDA)
    message(FATAL_ERROR "Pascal-compatible release packages require SUNSHINE_ENABLE_CUDA=ON.")
endif()
set(CUDA_FOUND OFF)
if(${SUNSHINE_ENABLE_CUDA})
    include(CheckLanguage)
    check_language(CUDA)

    if(CMAKE_CUDA_COMPILER)
        set(CUDA_FOUND ON)
        enable_language(CUDA)

        include("${CMAKE_CURRENT_LIST_DIR}/cuda_architectures.cmake")
    elseif(CUDA_FAIL_ON_MISSING OR SUNSHINE_REQUIRE_CUDA_PASCAL)
        message(FATAL_ERROR
                "CUDA not found.
                If this is intentional, set '-DSUNSHINE_ENABLE_CUDA=OFF' or '-DCUDA_FAIL_ON_MISSING=OFF'"
        )
    endif()
endif()
if(CUDA_FOUND)
    include_directories(SYSTEM "${CMAKE_SOURCE_DIR}/third-party/nvfbc")
    list(APPEND PLATFORM_TARGET_FILES
            "${CMAKE_SOURCE_DIR}/src/platform/linux/cuda.h"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/cuda.cu"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/cuda.cpp"
            "${CMAKE_SOURCE_DIR}/third-party/nvfbc/NvFBC.h")

    add_compile_definitions(SUNSHINE_BUILD_CUDA)
endif()

# libdrm is required for DRM (KMS), KWin ScreenCast and Wayland
include("${CMAKE_SOURCE_DIR}/cmake/dependencies/truehdr_linux.cmake")
if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    list(APPEND PLATFORM_TARGET_FILES "${CMAKE_SOURCE_DIR}/src/platform/linux/rtx_hdr_runtime.cpp")
endif()

find_package(LIBDRM REQUIRED)
if(LIBDRM_FOUND)
    include_directories(SYSTEM ${LIBDRM_INCLUDE_DIRS})
    list(APPEND PLATFORM_LIBRARIES ${LIBDRM_LIBRARIES})
endif()

# The Linux entry point always sanitizes its process capabilities before it
# parses configuration or initializes logging.  Keep libcap available even in
# portable/non-DRM Linux builds; only the KMS implementation itself is gated by
# SUNSHINE_ENABLE_DRM.
if(CMAKE_SYSTEM_NAME STREQUAL "Linux" OR ${SUNSHINE_ENABLE_DRM})
    find_package(LIBCAP REQUIRED)
else()
    set(LIBCAP_FOUND OFF)
endif()
if(CMAKE_SYSTEM_NAME STREQUAL "Linux" AND LIBCAP_FOUND)
    include_directories(SYSTEM ${LIBCAP_INCLUDE_DIRS})
    list(APPEND PLATFORM_LIBRARIES ${LIBCAP_LIBRARIES})
endif()

# drm
if(${SUNSHINE_ENABLE_DRM} AND LIBDRM_FOUND AND LIBCAP_FOUND)
    add_compile_definitions(SUNSHINE_BUILD_DRM)
    if(NOT CMAKE_SYSTEM_NAME STREQUAL "Linux")
        include_directories(SYSTEM ${LIBCAP_INCLUDE_DIRS})
        list(APPEND PLATFORM_LIBRARIES ${LIBCAP_LIBRARIES})
    endif()
    list(APPEND SUNSHINE_DEFINITIONS EGL_NO_X11=1)
endif()

# evdev
include(dependencies/libevdev_Sunshine)

# vaapi
if(${SUNSHINE_ENABLE_VAAPI})
    find_package(Libva REQUIRED)
else()
    set(LIBVA_FOUND OFF)
endif()
if(LIBVA_FOUND)
    add_compile_definitions(SUNSHINE_BUILD_VAAPI)
    include_directories(SYSTEM ${LIBVA_INCLUDE_DIR})
    list(APPEND PLATFORM_LIBRARIES ${LIBVA_LIBRARIES} ${LIBVA_DRM_LIBRARIES})
    list(APPEND PLATFORM_TARGET_FILES
            "${CMAKE_SOURCE_DIR}/src/platform/linux/vaapi.h"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/vaapi.cpp")
endif()

# vulkan video encoding (via FFmpeg)
if(${SUNSHINE_ENABLE_VULKAN})
    if(NOT SUNSHINE_SYSTEM_VULKAN_HEADERS)
        # use Vulkan headers from build-deps submodule (system headers may be too old, e.g. Ubuntu 22.04)
        set(VULKAN_HEADERS_DIR "${CMAKE_SOURCE_DIR}/third-party/build-deps/third-party/FFmpeg/Vulkan-Headers/include")
    else()
        find_package(VulkanHeaders REQUIRED)
        get_target_property(VULKAN_HEADERS_DIR Vulkan::Headers INTERFACE_INCLUDE_DIRECTORIES)
    endif()

    # PyroWave's Granite can register Vulkan::Headers before this check. Its
    # build-tree include path is a BUILD_INTERFACE expression, not a filesystem
    # name. Resolve expressions only for validation; retain the target's original
    # include directories below so every Vulkan consumer keeps the same headers.
    set(SUNSHINE_VULKAN_HEADERS_FOUND FALSE)
    foreach(SUNSHINE_VULKAN_HEADER_CANDIDATE IN LISTS VULKAN_HEADERS_DIR)
        if(SUNSHINE_VULKAN_HEADER_CANDIDATE MATCHES "^\\$<BUILD_INTERFACE:(.*)>$")
            set(SUNSHINE_VULKAN_HEADER_CANDIDATE "${CMAKE_MATCH_1}")
        elseif(SUNSHINE_VULKAN_HEADER_CANDIDATE MATCHES "^\\$<INSTALL_INTERFACE:")
            continue()
        endif()
        if(EXISTS "${SUNSHINE_VULKAN_HEADER_CANDIDATE}/vulkan/vulkan.h")
            set(SUNSHINE_VULKAN_HEADERS_FOUND TRUE)
            break()
        endif()
    endforeach()
    if(NOT SUNSHINE_VULKAN_HEADERS_FOUND)
        message(FATAL_ERROR "Vulkan headers not found in the selected include directories")
    endif()

    find_library(VULKAN_LIBRARY NAMES vulkan vulkan-1)
    if(NOT VULKAN_LIBRARY)
        message(FATAL_ERROR "libvulkan not found")
    endif()

    # prefer glslc, fall back to glslangValidator
    find_program(GLSLC_EXECUTABLE glslc)
    if(NOT GLSLC_EXECUTABLE)
        find_program(GLSLANG_EXECUTABLE glslangValidator)
    endif()
    if(NOT GLSLC_EXECUTABLE AND NOT GLSLANG_EXECUTABLE)
        message(FATAL_ERROR "Vulkan shader compiler not found (need glslc or glslangValidator)")
    endif()

    list(APPEND SUNSHINE_DEFINITIONS SUNSHINE_BUILD_VULKAN=1)
    include_directories(SYSTEM ${VULKAN_HEADERS_DIR})
    list(APPEND PLATFORM_LIBRARIES ${VULKAN_LIBRARY})
    list(APPEND PLATFORM_TARGET_FILES
            "${CMAKE_SOURCE_DIR}/src/platform/linux/vulkan_encode.h"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/vulkan_encode.cpp")

    # compile GLSL -> SPIR-V -> C include at build time
    set(VULKAN_SHADER_DIR "${CMAKE_BINARY_DIR}/generated-src/shaders")
    set(VULKAN_SHADER_SOURCE "${SUNSHINE_SOURCE_ASSETS_DIR}/linux/assets/shaders/vulkan/rgb2yuv.comp")
    set(VULKAN_SHADER_SPV "${VULKAN_SHADER_DIR}/rgb2yuv.spv")
    set(VULKAN_SHADER_DATA "${VULKAN_SHADER_DIR}/rgb2yuv.spv.inc")

    file(MAKE_DIRECTORY "${VULKAN_SHADER_DIR}")

    if(GLSLC_EXECUTABLE)
        add_custom_command(
                OUTPUT "${VULKAN_SHADER_SPV}"
                COMMAND ${GLSLC_EXECUTABLE} -O "${VULKAN_SHADER_SOURCE}" -o "${VULKAN_SHADER_SPV}"
                DEPENDS "${VULKAN_SHADER_SOURCE}"
                COMMENT "Compiling Vulkan shader rgb2yuv.comp (glslc)"
                VERBATIM)
    else()
        add_custom_command(
                OUTPUT "${VULKAN_SHADER_SPV}"
                COMMAND ${GLSLANG_EXECUTABLE} -V -o "${VULKAN_SHADER_SPV}" "${VULKAN_SHADER_SOURCE}"
                DEPENDS "${VULKAN_SHADER_SOURCE}"
                COMMENT "Compiling Vulkan shader rgb2yuv.comp (glslangValidator)"
                VERBATIM)
    endif()

    add_custom_command(
            OUTPUT "${VULKAN_SHADER_DATA}"
            COMMAND ${CMAKE_COMMAND} -DSPV_FILE=${VULKAN_SHADER_SPV} -DOUT_FILE=${VULKAN_SHADER_DATA}
                -P "${CMAKE_SOURCE_DIR}/cmake/scripts/binary_to_c.cmake"
            DEPENDS "${VULKAN_SHADER_SPV}"
            COMMENT "Generating C include from rgb2yuv.spv"
            VERBATIM)

    add_custom_target(vulkan_shaders
            DEPENDS "${VULKAN_SHADER_DATA}"
            COMMENT "Vulkan shader compilation")
    set(SUNSHINE_TARGET_DEPENDENCIES ${SUNSHINE_TARGET_DEPENDENCIES} vulkan_shaders)
endif()

# The capture in Rust needs these for every backend
find_package(Wayland REQUIRED)
pkg_check_modules(GIO gio-2.0 gio-unix-2.0 REQUIRED)
pkg_check_modules(PIPEWIRE libpipewire-0.3 REQUIRED)
add_compile_definitions(
        SUNSHINE_BUILD_GAMESCOPE
        SUNSHINE_BUILD_KWIN
        SUNSHINE_BUILD_PORTAL
        SUNSHINE_BUILD_WAYLAND
        SUNSHINE_BUILD_X11)
# Read-only KWin DPMS state observation for failed physical-topology recovery.
GEN_WAYLAND("${CMAKE_SOURCE_DIR}/third-party/plasma-wayland-protocols/src/protocols" "" dpms)
include_directories(
        SYSTEM
        ${WAYLAND_INCLUDE_DIRS}
        ${GIO_INCLUDE_DIRS}
        ${CMAKE_BINARY_DIR}/generated-src
)
list(APPEND PLATFORM_LIBRARIES ${WAYLAND_LIBRARIES} ${GIO_LIBRARIES} gbm)

# tray icon
if(${SUNSHINE_ENABLE_TRAY})
    pkg_check_modules(APPINDICATOR ayatana-appindicator3-0.1)
    if(APPINDICATOR_FOUND)
        list(APPEND SUNSHINE_DEFINITIONS TRAY_AYATANA_APPINDICATOR=1)
    else()
        pkg_check_modules(APPINDICATOR appindicator3-0.1)
        if(APPINDICATOR_FOUND)
            list(APPEND SUNSHINE_DEFINITIONS TRAY_LEGACY_APPINDICATOR=1)
        endif ()
    endif()
    pkg_check_modules(LIBNOTIFY libnotify)
    if(NOT APPINDICATOR_FOUND OR NOT LIBNOTIFY_FOUND)
        message(STATUS "APPINDICATOR_FOUND: ${APPINDICATOR_FOUND}")
        message(STATUS "LIBNOTIFY_FOUND: ${LIBNOTIFY_FOUND}")
        message(FATAL_ERROR "Couldn't find either appindicator or libnotify")
    else()
        include_directories(SYSTEM ${APPINDICATOR_INCLUDE_DIRS} ${LIBNOTIFY_INCLUDE_DIRS})
        link_directories(${APPINDICATOR_LIBRARY_DIRS} ${LIBNOTIFY_LIBRARY_DIRS})

        list(APPEND PLATFORM_TARGET_FILES "${CMAKE_SOURCE_DIR}/third-party/tray/src/tray_linux.c")
        list(APPEND SUNSHINE_EXTERNAL_LIBRARIES ${APPINDICATOR_LIBRARIES} ${LIBNOTIFY_LIBRARIES})
    endif()

    set(SUNSHINE_TRAY_PREFIX "${PROJECT_FQDN}")
    list(APPEND SUNSHINE_DEFINITIONS SUNSHINE_TRAY_PREFIX="${SUNSHINE_TRAY_PREFIX}")
else()
    set(SUNSHINE_TRAY 0)
    message(STATUS "Tray icon disabled")
endif()

# These need to be set before adding the inputtino subdirectory in order for them to be picked up
set(LIBEVDEV_CUSTOM_INCLUDE_DIR "${EVDEV_INCLUDE_DIR}")
set(LIBEVDEV_CUSTOM_LIBRARY "${EVDEV_LIBRARY}")
if(FREEBSD)
    set(USE_UHID OFF)
endif()

add_subdirectory("${CMAKE_SOURCE_DIR}/third-party/inputtino")
list(APPEND SUNSHINE_EXTERNAL_LIBRARIES inputtino::libinputtino)
file(GLOB_RECURSE INPUTTINO_SOURCES
        ${CMAKE_SOURCE_DIR}/src/platform/linux/input/inputtino*.h
        ${CMAKE_SOURCE_DIR}/src/platform/linux/input/inputtino*.cpp)
list(APPEND PLATFORM_TARGET_FILES ${INPUTTINO_SOURCES})

# build libevdev before the libinputtino target
if(EXTERNAL_PROJECT_LIBEVDEV_USED)
    add_dependencies(libinputtino libevdev)
endif()

# AppImage and Flatpak
if (${SUNSHINE_BUILD_APPIMAGE})
    list(APPEND SUNSHINE_DEFINITIONS SUNSHINE_BUILD_APPIMAGE=1)
endif ()
if (${SUNSHINE_BUILD_FLATPAK})
    list(APPEND SUNSHINE_DEFINITIONS SUNSHINE_BUILD_FLATPAK=1)
endif ()

list(APPEND PLATFORM_TARGET_FILES
        "${CMAKE_SOURCE_DIR}/src/platform/linux/graphics.h"
        "${CMAKE_SOURCE_DIR}/src/platform/linux/graphics.cpp"
        "${CMAKE_SOURCE_DIR}/src/platform/linux/linux_capture.cpp"
        "${CMAKE_SOURCE_DIR}/src/platform/linux/misc.h"
        "${CMAKE_SOURCE_DIR}/src/platform/linux/misc.cpp"
        "${CMAKE_SOURCE_DIR}/src/platform/linux/mangohud_policy.h")
if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    list(APPEND SUNSHINE_EXTERNAL_LIBRARIES glad_gles2)
    list(APPEND PLATFORM_TARGET_FILES
            "${CMAKE_SOURCE_DIR}/src/platform/linux/gpu_snapshot.cpp"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/gpu_snapshot.h"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/routed_link.h"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/frame_limiter.cpp"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/display.h"
            "${CMAKE_SOURCE_DIR}/src/platform/linux/display.cpp")
endif()

list(APPEND PLATFORM_LIBRARIES
        dl)

list(APPEND SUNSHINE_EXTERNAL_LIBRARIES glad)

if(SUNSHINE_ENABLE_PYROWAVE AND CMAKE_SYSTEM_NAME STREQUAL "Linux")
    find_package(LIBDRM REQUIRED)
    find_program(PYROWAVE_GLSLC glslc)
    if(PYROWAVE_GLSLC)
        set(PYROWAVE_SHADER_COMPILER ${PYROWAVE_GLSLC})
        set(PYROWAVE_SHADER_FLAGS -O)
    else()
        find_program(PYROWAVE_GLSLANG glslangValidator REQUIRED)
        set(PYROWAVE_SHADER_COMPILER ${PYROWAVE_GLSLANG})
        set(PYROWAVE_SHADER_FLAGS -V)
    endif()
    set(PYROWAVE_SHADER_DIR "${CMAKE_BINARY_DIR}/generated-src/shaders")
    file(MAKE_DIRECTORY "${PYROWAVE_SHADER_DIR}")
    set(PYROWAVE_SHADER "${SUNSHINE_SOURCE_ASSETS_DIR}/linux/assets/shaders/vulkan/pyrowave.comp")
    add_custom_command(OUTPUT "${PYROWAVE_SHADER_DIR}/pyrowave.spv.inc"
        COMMAND ${PYROWAVE_SHADER_COMPILER} ${PYROWAVE_SHADER_FLAGS} "${PYROWAVE_SHADER}" -o "${PYROWAVE_SHADER_DIR}/pyrowave.spv"
        COMMAND ${CMAKE_COMMAND} -DSPV_FILE=${PYROWAVE_SHADER_DIR}/pyrowave.spv
            -DOUT_FILE=${PYROWAVE_SHADER_DIR}/pyrowave.spv.inc
            -P "${CMAKE_SOURCE_DIR}/cmake/scripts/binary_to_c.cmake"
        DEPENDS "${PYROWAVE_SHADER}" "${CMAKE_SOURCE_DIR}/cmake/scripts/binary_to_c.cmake"
        VERBATIM)
    add_library(pyrowave-linux STATIC
        "${CMAKE_SOURCE_DIR}/src/platform/linux/pyrowave_core.cpp"
        "${PYROWAVE_SHADER_DIR}/pyrowave.spv.inc")
    target_compile_features(pyrowave-linux PRIVATE cxx_std_17)
    target_compile_options(pyrowave-linux PRIVATE -fvisibility=hidden)
    target_include_directories(pyrowave-linux PRIVATE "${CMAKE_BINARY_DIR}/generated-src" ${LIBDRM_INCLUDE_DIRS})
    target_link_libraries(pyrowave-linux PRIVATE pyrowave granite-vulkan)
    if(TARGET linux-truehdr)
        target_link_libraries(pyrowave-linux PRIVATE linux-truehdr)
        target_compile_definitions(pyrowave-linux PRIVATE SUNSHINE_ENABLE_NV_TRUEHDR=1)
    endif()
    list(APPEND PLATFORM_LIBRARIES pyrowave-linux)
    list(APPEND PLATFORM_TARGET_FILES "${CMAKE_SOURCE_DIR}/src/platform/linux/pyrowave_encode.cpp")
endif()

list(APPEND PLATFORM_TARGET_FILES "${CMAKE_SOURCE_DIR}/src/platform/linux/managed_app_focus.cpp")
