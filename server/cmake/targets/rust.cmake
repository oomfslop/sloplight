# The server (crates/server)
set(_rust_features "")
set(_rust_environment "")
if(SUNSHINE_ENABLE_PYROWAVE)
    list(APPEND _rust_features pyrowave)
endif()
if(SUNSHINE_ENABLE_VULKAN)
    list(APPEND _rust_features vulkan)
endif()
if(SUNSHINE_BUILD_STEAMOS)
    list(APPEND _rust_features steamos)
endif()
if(SUNSHINE_ENABLE_CUDA)
    list(APPEND _rust_features cuda)
    if(CMAKE_CUDA_COMPILER)
        list(APPEND _rust_environment "NVCC=${CMAKE_CUDA_COMPILER}")
    endif()
    if(CMAKE_CUDA_HOST_COMPILER)
        list(APPEND _rust_environment "NVCC_FLAGS=${CMAKE_CUDA_FLAGS} -ccbin=${CMAKE_CUDA_HOST_COMPILER}")
    elseif(CMAKE_CUDA_FLAGS)
        list(APPEND _rust_environment "NVCC_FLAGS=${CMAKE_CUDA_FLAGS}")
    endif()
endif()
if(SUNSHINE_REQUIRE_CUDA_PASCAL)
    if(NOT SUNSHINE_ENABLE_CUDA)
        message(FATAL_ERROR "Pascal-compatible release packages require SUNSHINE_ENABLE_CUDA=ON.")
    endif()
    list(APPEND _rust_features cuda-pascal)
endif()
if(SUNSHINE_TRUEHDR_RUNTIME_DIR)
    list(APPEND _rust_environment "TRUEHDR_RUNTIME_DIR=${SUNSHINE_TRUEHDR_RUNTIME_DIR}")
endif()
if(Opus_LIBRARY MATCHES "\\.a$")
    list(APPEND _rust_environment "OPUS_LIB_STATIC=true")
endif()
cmake_path(GET Opus_LIBRARY PARENT_PATH _opus_directory)
string(REPLACE "-" "_" _rust_target "${_rust_target}")
string(TOUPPER "${CMAKE_BUILD_TYPE}" _build_type)
set(_link_flags "${CMAKE_CXX_FLAGS} ${CMAKE_CXX_FLAGS_${_build_type}} ${CMAKE_EXE_LINKER_FLAGS} ${CMAKE_EXE_LINKER_FLAGS_${_build_type}}")
list(APPEND _rust_environment "CMAKE=${CMAKE_COMMAND}" "CMAKE_GENERATOR=${CMAKE_GENERATOR}"
        "CFLAGS_${_rust_target}=${CMAKE_C_FLAGS} ${CMAKE_C_FLAGS_${_build_type}}"
        "CXXFLAGS_${_rust_target}=${CMAKE_CXX_FLAGS} ${CMAKE_CXX_FLAGS_${_build_type}}")
if(WIN32)
    list(APPEND _rust_environment "LDFLAGS=${_link_flags}"
            "MINHOOK_LIBRARY=${MINHOOK_LIBRARY}"
            "SQLITE3_LIB_DIR=${SQLITE3_LIBDIR}" "SQLITE3_STATIC=1")
else()
    # Cargo's own link arguments come after libraries that these flags may have to come before
    set(_linker "${CMAKE_BINARY_DIR}/cargo-linker")
    file(GENERATE OUTPUT "${_linker}"
            CONTENT "#!/bin/sh\nexec \"${CMAKE_C_COMPILER}\" ${_link_flags} \"$@\"\n"
            FILE_PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE)
    string(TOUPPER "CARGO_TARGET_${_rust_target}_LINKER" _linker_variable)
    list(APPEND _rust_environment "CC=${CMAKE_C_COMPILER}" "CXX=${CMAKE_CXX_COMPILER}"
            "${_linker_variable}=${_linker}")
endif()
if(APPLE)
    list(APPEND _rust_environment "MACOSX_DEPLOYMENT_TARGET=${CMAKE_OSX_DEPLOYMENT_TARGET}")
    if(SUNSHINE_BUILD_HOMEBREW)
        list(APPEND _rust_environment "INFO_PLIST=${APPLE_PLIST_FILE}")
    endif()
endif()
if(SUNSHINE_EXECUTABLE_LINK)
    cmake_path(GET SUNSHINE_EXECUTABLE FILENAME _executable_name)
    set(_link_command COMMAND ${CMAKE_COMMAND} -E create_symlink "${_executable_name}" "${SUNSHINE_EXECUTABLE_LINK}")
endif()
cmake_path(GET SUNSHINE_EXECUTABLE PARENT_PATH _executable_directory)
set(_rust_library "${SUNSHINE_CARGO_OUTPUT_DIR}/libsloplight_server.a")
list(JOIN _rust_features "," _rust_features)
add_custom_target(sunshine ALL
    COMMAND ${CMAKE_COMMAND} -E env
            "FFMPEG_DIR=${FFMPEG_PREPARED_BINARIES}" "WEB_UI_DIR=${SUNSHINE_WEB_OUTPUT_DIR}"
            "OPUS_LIB_DIR=${_opus_directory}" ${SUNSHINE_BUILD_INFO} ${_rust_environment}
            "${CARGO_EXECUTABLE}" build -p server --features "${_rust_features}" ${SUNSHINE_CARGO_ARGUMENTS}
    COMMAND ${CMAKE_COMMAND} -E make_directory "${_executable_directory}"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different
            "${SUNSHINE_CARGO_OUTPUT_DIR}/sunshine${CMAKE_EXECUTABLE_SUFFIX}" "${SUNSHINE_EXECUTABLE}"
    ${_link_command}
    BYPRODUCTS "${_rust_library}"
    WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}/.."
    USES_TERMINAL
    VERBATIM
)
add_dependencies(sunshine web_ui)

if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    # For the packaged helpers
    add_library(rust_server STATIC IMPORTED GLOBAL)
    set_target_properties(rust_server PROPERTIES
        IMPORTED_LOCATION "${_rust_library}"
        INTERFACE_LINK_LIBRARIES "m;${CMAKE_DL_LIBS};pulse-simple;pulse;wayland-client;gbm;pipewire-0.3")
    add_dependencies(rust_server sunshine)
endif()
