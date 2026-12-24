# common compile definitions
# this file will also load platform specific definitions

# setup assets directory
if(NOT SUNSHINE_ASSETS_DIR)
    set(SUNSHINE_ASSETS_DIR "assets")
endif()

# platform specific compile definitions
if(WIN32)
    include(${CMAKE_MODULE_PATH}/compile_definitions/windows.cmake)
elseif(UNIX)
    include(${CMAKE_MODULE_PATH}/compile_definitions/unix.cmake)

    if(APPLE)
        include(${CMAKE_MODULE_PATH}/compile_definitions/macos.cmake)
    else()
        include(${CMAKE_MODULE_PATH}/compile_definitions/linux.cmake)
    endif()
endif()

if(NOT SUNSHINE_ASSETS_DIR_DEF)
    set(SUNSHINE_ASSETS_DIR_DEF "${SUNSHINE_ASSETS_DIR}")
endif()
list(APPEND SUNSHINE_BUILD_INFO
        "ASSETS_DIR=${SUNSHINE_ASSETS_DIR_DEF}"
        "PUBLISHER_NAME=${SUNSHINE_PUBLISHER_NAME}"
        "PUBLISHER_WEBSITE=${SUNSHINE_PUBLISHER_WEBSITE}"
        "PUBLISHER_ISSUE_URL=${SUNSHINE_PUBLISHER_ISSUE_URL}")

include_directories(BEFORE "${CMAKE_SOURCE_DIR}")

list(APPEND SUNSHINE_EXTERNAL_LIBRARIES
        rust_server
        ${CMAKE_THREAD_LIBS_INIT}
        ${SQLITE3_LIBRARIES}
        ${Opus_LIBRARY}
        ${FFMPEG_LIBRARIES}
        ${Boost_LIBRARIES}
        ${PLATFORM_LIBRARIES})
