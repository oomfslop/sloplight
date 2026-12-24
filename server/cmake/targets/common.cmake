# common target definitions
# this file will also load platform specific macros

if(APPLE AND NOT SUNSHINE_BUILD_HOMEBREW)
    add_executable(sunshine MACOSX_BUNDLE ${SUNSHINE_TARGET_FILES})
else()
    add_executable(sunshine ${SUNSHINE_TARGET_FILES})
endif()
foreach(dep ${SUNSHINE_TARGET_DEPENDENCIES})
    add_dependencies(sunshine ${dep})  # compile these before sunshine
endforeach()

include(${CMAKE_MODULE_PATH}/targets/web.cmake)
add_dependencies(sunshine web_ui)
target_sources(sunshine PRIVATE "${SUNSHINE_WEB_EMBED_SOURCE}")
set_source_files_properties("${SUNSHINE_WEB_EMBED_SOURCE}" PROPERTIES COMPILE_OPTIONS -Wno-overlength-strings)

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
target_compile_definitions(sunshine PUBLIC ${SUNSHINE_DEFINITIONS})

# Logging integration flags are provided via SUNSHINE_DEFINITIONS to avoid duplicates
set_target_properties(sunshine PROPERTIES CXX_STANDARD 23)
if(NOT SUNSHINE_BUILD_STEAMOS)
    set_target_properties(sunshine PROPERTIES
            VERSION ${PROJECT_VERSION}
            SOVERSION ${PROJECT_VERSION_MAJOR})
endif()

target_compile_options(sunshine PRIVATE $<$<COMPILE_LANGUAGE:CXX>:${SUNSHINE_COMPILE_OPTIONS}>)

# docs
if(BUILD_DOCS)
    add_subdirectory(third-party/doxyconfig docs)
endif()

# src/nvhttp
string(TOUPPER "x${CMAKE_BUILD_TYPE}" BUILD_TYPE)
if("${BUILD_TYPE}" STREQUAL "XDEBUG")
    if(WIN32)
        set_source_files_properties("${CMAKE_SOURCE_DIR}/src/nvhttp.cpp"
                DIRECTORY "${CMAKE_SOURCE_DIR}"
                PROPERTIES COMPILE_FLAGS -O2)
    endif()
else()
    add_definitions(-DNDEBUG)
endif()
