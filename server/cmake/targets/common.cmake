# common target definitions
# this file will also load platform specific macros

if(APPLE AND NOT SUNSHINE_BUILD_HOMEBREW)
    add_executable(sunshine MACOSX_BUNDLE "${CMAKE_SOURCE_DIR}/src/main.c" ${PLATFORM_TARGET_FILES})
else()
    add_executable(sunshine "${CMAKE_SOURCE_DIR}/src/main.c" ${PLATFORM_TARGET_FILES})
endif()
# PyroWave is in C++
set_target_properties(sunshine PROPERTIES LINKER_LANGUAGE CXX)

include(${CMAKE_MODULE_PATH}/targets/web.cmake)
include(${CMAKE_MODULE_PATH}/targets/rust.cmake)

# platform specific target definitions
if(WIN32)
    include(${CMAKE_MODULE_PATH}/targets/windows.cmake)
elseif(UNIX)
    include(${CMAKE_MODULE_PATH}/targets/unix.cmake)

    if(APPLE)
        include(${CMAKE_MODULE_PATH}/targets/macos.cmake)
    else()
        include(${CMAKE_MODULE_PATH}/targets/linux.cmake)
    endif()
endif()

target_link_libraries(sunshine ${SUNSHINE_EXTERNAL_LIBRARIES} ${EXTRA_LIBS})
if(TARGET sunshine_libvirtualdisplay_uapi)
    target_link_libraries(sunshine sunshine_libvirtualdisplay_uapi)
endif()
if(NOT SUNSHINE_BUILD_STEAMOS)
    set_target_properties(sunshine PROPERTIES
            VERSION ${PROJECT_VERSION}
            SOVERSION ${PROJECT_VERSION_MAJOR})
endif()

# docs
if(BUILD_DOCS)
    add_subdirectory(third-party/doxyconfig docs)
endif()
