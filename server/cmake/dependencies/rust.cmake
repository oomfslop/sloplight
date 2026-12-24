# The parts of the server written in Rust (crates/server), as a static library
find_program(CARGO_EXECUTABLE cargo HINTS "$ENV{USERPROFILE}/.cargo/bin" "$ENV{HOME}/.cargo/bin" REQUIRED)

set(SUNSHINE_CARGO_OUTPUT_DIR "${CMAKE_BINARY_DIR}/cargo/release")
set(SUNSHINE_CARGO_ARGUMENTS --release --locked --target-dir "${CMAKE_BINARY_DIR}/cargo")
set(_rust_platform_libraries "")
if(WIN32)
    # The default Windows toolchain links with MSVC
    if(CMAKE_SYSTEM_PROCESSOR MATCHES "AMD64")
        set(_rust_target x86_64-pc-windows-gnu)
    else()
        set(_rust_target aarch64-pc-windows-gnullvm)
    endif()
    set(SUNSHINE_CARGO_OUTPUT_DIR "${CMAKE_BINARY_DIR}/cargo/${_rust_target}/release")
    list(APPEND SUNSHINE_CARGO_ARGUMENTS --target ${_rust_target})
    set(_rust_platform_libraries bcrypt ntdll userenv winmm ws2_32)
elseif(APPLE)
    set(_rust_platform_libraries iconv)
else()
    include("${CMAKE_CURRENT_LIST_DIR}/cuda.cmake")
    include("${CMAKE_CURRENT_LIST_DIR}/truehdr_linux.cmake")
    set(_rust_platform_libraries m ${CMAKE_DL_LIBS} pulse-simple pulse wayland-client gbm pipewire-0.3)
endif()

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
if(CUDA_FOUND)
    list(APPEND _rust_features cuda)
    list(APPEND _rust_environment "NVCC=${CMAKE_CUDA_COMPILER}" "NVCC_FLAGS=${SUNSHINE_NVCC_FLAGS}")
endif()
if(SUNSHINE_TRUEHDR_RUNTIME_DIR)
    list(APPEND _rust_environment "TRUEHDR_RUNTIME_DIR=${SUNSHINE_TRUEHDR_RUNTIME_DIR}")
endif()
list(JOIN _rust_features "," _rust_features)
add_custom_target(rust_server_build
    COMMAND ${CMAKE_COMMAND} -E env "MACOSX_DEPLOYMENT_TARGET=${CMAKE_OSX_DEPLOYMENT_TARGET}"
            "FFMPEG_DIR=${FFMPEG_PREPARED_BINARIES}" ${_rust_environment}
            "${CARGO_EXECUTABLE}" build -p server --features "${_rust_features}" ${SUNSHINE_CARGO_ARGUMENTS}
    BYPRODUCTS "${_rust_library}"
    WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}/.."
    USES_TERMINAL
    VERBATIM
)
add_library(rust_server STATIC IMPORTED GLOBAL)
set_target_properties(rust_server PROPERTIES
    IMPORTED_LOCATION "${_rust_library}"
    INTERFACE_LINK_LIBRARIES "${_rust_platform_libraries}")
add_dependencies(rust_server rust_server_build)
if(SUNSHINE_ENABLE_PYROWAVE)
    target_link_libraries(rust_server INTERFACE pyrowave::capi)
endif()
