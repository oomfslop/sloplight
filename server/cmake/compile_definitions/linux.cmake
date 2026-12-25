# linux specific compile definitions

# AppImage
if(${SUNSHINE_BUILD_APPIMAGE})
    # use relative assets path for AppImage
    string(REPLACE "${CMAKE_INSTALL_PREFIX}" ".${CMAKE_INSTALL_PREFIX}" SUNSHINE_ASSETS_DIR_DEF ${SUNSHINE_ASSETS_DIR})
endif()

find_package(Wayland REQUIRED)
pkg_check_modules(GIO gio-2.0 gio-unix-2.0 REQUIRED)
# Read-only KWin DPMS state observation for failed physical-topology recovery.
GEN_WAYLAND("${CMAKE_SOURCE_DIR}/third-party/plasma-wayland-protocols/src/protocols" "" dpms)
include_directories(
        SYSTEM
        ${WAYLAND_INCLUDE_DIRS}
        ${GIO_INCLUDE_DIRS}
        ${CMAKE_BINARY_DIR}/generated-src
)

# tray icon
if(${SUNSHINE_ENABLE_TRAY})
    set(SUNSHINE_TRAY_PREFIX "${PROJECT_FQDN}")
    list(APPEND SUNSHINE_BUILD_INFO "TRAY_PREFIX=${SUNSHINE_TRAY_PREFIX}")
else()
    set(SUNSHINE_TRAY 0)
    message(STATUS "Tray icon disabled")
endif()
