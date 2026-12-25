#
# Loads FFmpeg pre-compiled binaries from GitHub releases or a user-specified path
#
include_guard(GLOBAL)

# ffmpeg pre-compiled binaries
if(NOT DEFINED FFMPEG_PREPARED_BINARIES)
    find_package(Python3 REQUIRED COMPONENTS Interpreter)
    execute_process(
        COMMAND "${Python3_EXECUTABLE}" "${CMAKE_CURRENT_LIST_DIR}/../../scripts/fetch_ffmpeg.py"
                "${CMAKE_BINARY_DIR}/_deps" "${CMAKE_SYSTEM_NAME}-${CMAKE_SYSTEM_PROCESSOR}"
        OUTPUT_VARIABLE FFMPEG_PREPARED_BINARIES
        OUTPUT_STRIP_TRAILING_WHITESPACE
        COMMAND_ERROR_IS_FATAL ANY)
endif()
message(STATUS "Using FFmpeg binaries at ${FFMPEG_PREPARED_BINARIES}")

# Set platform-specific libraries
if(NOT DEFINED FFMPEG_PLATFORM_LIBRARIES)
    if(WIN32)
        set(FFMPEG_PLATFORM_LIBRARIES mfplat ole32 strmiids mfuuid vpl)
    elseif(APPLE)
        set(FFMPEG_PLATFORM_LIBRARIES
            "-framework CoreFoundation"
            "-framework CoreMedia"
            "-framework CoreVideo"
            "-framework VideoToolbox"
            "-framework AudioToolbox")
    elseif(UNIX)
        set(FFMPEG_PLATFORM_LIBRARIES numa va va-drm va-x11 X11)
    endif()
endif()

set(FFMPEG_LIBRARIES
    "${FFMPEG_PREPARED_BINARIES}/lib/libavcodec.a"
    "${FFMPEG_PREPARED_BINARIES}/lib/libswscale.a"
    "${FFMPEG_PREPARED_BINARIES}/lib/libavutil.a"
    "${FFMPEG_PREPARED_BINARIES}/lib/libcbs.a"
)
foreach(_library IN ITEMS libSvtAv1Enc libx264 libx265 libhdr10plus)
    if(EXISTS "${FFMPEG_PREPARED_BINARIES}/lib/${_library}.a")
        list(APPEND FFMPEG_LIBRARIES "${FFMPEG_PREPARED_BINARIES}/lib/${_library}.a")
    endif()
endforeach()
list(APPEND FFMPEG_LIBRARIES ${FFMPEG_PLATFORM_LIBRARIES})

if(WIN32)
    # Static libavutil uses BCrypt for av_random_bytes(). Keep its system
    # dependency with FFmpeg so focused consumers do not rely on the host's
    # larger Windows link list, including with user-provided FFmpeg binaries.
    list(APPEND FFMPEG_LIBRARIES bcrypt)
endif()
