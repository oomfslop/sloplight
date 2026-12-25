# The parts of the server written in Rust (crates/server), as a static library
set(_rust_library "${SUNSHINE_CARGO_OUTPUT_DIR}/libsloplight_server.a")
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
list(JOIN _rust_features "," _rust_features)
add_custom_target(rust_server_build
    COMMAND ${CMAKE_COMMAND} -E env "MACOSX_DEPLOYMENT_TARGET=${CMAKE_OSX_DEPLOYMENT_TARGET}"
            "FFMPEG_DIR=${FFMPEG_PREPARED_BINARIES}" "WEB_UI_DIR=${SUNSHINE_WEB_OUTPUT_DIR}"
            ${SUNSHINE_BUILD_INFO} ${_rust_environment}
            "${CARGO_EXECUTABLE}" build -p server --lib --features "${_rust_features}" ${SUNSHINE_CARGO_ARGUMENTS}
    BYPRODUCTS "${_rust_library}"
    WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}/.."
    USES_TERMINAL
    VERBATIM
)
add_dependencies(rust_server_build web_ui)
add_library(rust_server STATIC IMPORTED GLOBAL)
set_target_properties(rust_server PROPERTIES
    IMPORTED_LOCATION "${_rust_library}"
    INTERFACE_LINK_LIBRARIES "${_rust_platform_libraries}")
add_dependencies(rust_server rust_server_build)
if(SUNSHINE_ENABLE_PYROWAVE)
    target_link_libraries(rust_server INTERFACE pyrowave::capi)
endif()
