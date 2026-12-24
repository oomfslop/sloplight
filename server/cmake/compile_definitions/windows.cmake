# windows specific compile definitions

set(CMAKE_EXE_LINKER_FLAGS "${CMAKE_EXE_LINKER_FLAGS} -static")

execute_process(
    COMMAND "${Python3_EXECUTABLE}" "${CMAKE_SOURCE_DIR}/scripts/version.py" --file-version "${PROJECT_VERSION_FULL}"
    OUTPUT_VARIABLE PROJECT_FILE_VERSION
    OUTPUT_STRIP_TRAILING_WHITESPACE
    COMMAND_ERROR_IS_FATAL ANY)
message(STATUS "PROJECT_FILE_VERSION=${PROJECT_FILE_VERSION}")
list(APPEND SUNSHINE_BUILD_INFO
        "APP_USER_MODEL_ID=${WINDOWS_APP_USER_MODEL_ID}"
        "PROJECT_FILE_VERSION=${PROJECT_FILE_VERSION}"
        "RESOURCE_DIR=${SUNSHINE_CARGO_OUTPUT_DIR}")

# The small tools and the helpers are written in Rust (crates/windows-tools, crates/display-helper, crates/wgc-capture)
set(SUNSHINE_RUST_TOOLS audio-info dxgi-info sloplight_launchables sunshine_display_helper sunshine_end_stream_hotkey sunshine_wgc_capture sunshinesvc)
set(_rust_tool_files "")
foreach(_rust_tool IN LISTS SUNSHINE_RUST_TOOLS)
    list(APPEND _rust_tool_files "${SUNSHINE_CARGO_OUTPUT_DIR}/${_rust_tool}.exe")
endforeach()
add_custom_target(rust_tools ALL
    COMMAND ${CMAKE_COMMAND} -E env "PROJECT_FILE_VERSION=${PROJECT_FILE_VERSION}"
            "PROJECT_VERSION=${PROJECT_VERSION_FULL}" "PUBLISHER_NAME=${SUNSHINE_PUBLISHER_NAME}"
            "${CARGO_EXECUTABLE}" build -p windows-tools -p display-helper -p wgc-capture ${SUNSHINE_CARGO_ARGUMENTS}
    COMMAND ${CMAKE_COMMAND} -E make_directory "${CMAKE_BINARY_DIR}/tools" "${CMAKE_BINARY_DIR}/wix_payload/tools"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different ${_rust_tool_files} "${CMAKE_BINARY_DIR}/tools"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different "${CMAKE_BINARY_DIR}/tools/sunshinesvc.exe" "${CMAKE_BINARY_DIR}/wix_payload/tools"
    WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}/.."
    USES_TERMINAL
    VERBATIM
)

# ViGEmBus version
set(VIGEMBUS_PACKAGED_V "1.21.442")
set(VIGEMBUS_PACKAGED_V_2 "${VIGEMBUS_PACKAGED_V}.0")
list(APPEND SUNSHINE_BUILD_INFO "VIGEMBUS_PACKAGED_VERSION=${VIGEMBUS_PACKAGED_V_2}")

list(APPEND PLATFORM_LIBRARIES windowsapp)

list(PREPEND PLATFORM_LIBRARIES
        advapi32
        cfgmgr32
        d3d11
        D3DCompiler
        dwmapi
        dxgi
        iphlpapi
        libssp.a
        libstdc++.a
        libwinpthread.a
        minhook::minhook
        ntdll
        ole32
        powrprof
        setupapi
        shlwapi
        shell32
        crypt32
        taskschd
        synchronization.lib
        Windowscodecs
        userenv
        wintrust
        ws2_32
        wsock32
)
