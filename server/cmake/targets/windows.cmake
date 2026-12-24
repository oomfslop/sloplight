# windows specific target definitions
set_target_properties(sunshine PROPERTIES LINK_SEARCH_START_STATIC 1)
list(APPEND SUNSHINE_EXTERNAL_LIBRARIES
        Windowsapp.lib
        Wtsapi32.lib
        Mscms.lib
        version.lib)

# The version and icon, from crates/server/build.rs
target_link_options(sunshine PRIVATE "${SUNSHINE_CARGO_OUTPUT_DIR}/main_res.o")

add_dependencies(sunshine rust_tools)

# Build lightweight uninstall UI executable (same UX as installer, no embedded MSI payload)
set(SUNSHINE_UNINSTALL_UI_EXE "${CMAKE_BINARY_DIR}/uninstall.exe")
add_custom_command(
    OUTPUT "${SUNSHINE_UNINSTALL_UI_EXE}"
    COMMAND powershell -NoProfile -ExecutionPolicy Bypass -File "${CMAKE_SOURCE_DIR}/packaging/windows/bootstrapper/build_bootstrapper.ps1" -BuildDir "${CMAKE_BINARY_DIR}" -FileVersion "${PROJECT_FILE_VERSION}" -UninstallOnly -OutputName "uninstall.exe" -DisableSignPath
    COMMAND ${CMAKE_COMMAND} -E copy_if_different "${CMAKE_BINARY_DIR}/cpack_artifacts/uninstall.exe" "${SUNSHINE_UNINSTALL_UI_EXE}"
    DEPENDS "${CMAKE_SOURCE_DIR}/packaging/windows/bootstrapper/build_bootstrapper.ps1"
            "${CMAKE_SOURCE_DIR}/packaging/windows/bootstrapper/VibeshineInstaller.cs"
            "${CMAKE_SOURCE_DIR}/packaging/windows/bootstrapper/app.manifest"
            "${CMAKE_SOURCE_DIR}/LICENSE"
            "${CMAKE_SOURCE_DIR}/sunshine.ico"
    COMMENT "Building lightweight Vibeshine uninstaller UI"
)
add_custom_target(build_uninstall_ui ALL DEPENDS "${SUNSHINE_UNINSTALL_UI_EXE}")

set(SUNSHINE_WINDOWS_PACKAGED_TARGETS sunshine rust_tools)

# Convenience target to build MSI via CPack (WiX)
add_custom_target(package_msi
    COMMAND "${CMAKE_CPACK_COMMAND}" -G WIX -C "$<IF:$<CONFIG:>,${CMAKE_BUILD_TYPE},$<CONFIG>>"
    DEPENDS ${SUNSHINE_WINDOWS_PACKAGED_TARGETS} build_uninstall_ui web_ui
    COMMENT "Building MSI installer via CPack (WiX)"
)

# Build a standalone ZIP with an as-caller physical-desktop launcher.
add_custom_target(package_portable
    COMMAND "${CMAKE_CPACK_COMMAND}" -G ZIP --config "${CMAKE_BINARY_DIR}/CPackConfig.cmake"
        -C "$<IF:$<CONFIG:>,${CMAKE_BUILD_TYPE},$<CONFIG>>"
    DEPENDS ${SUNSHINE_WINDOWS_PACKAGED_TARGETS} build_uninstall_ui web_ui
    COMMENT "Building portable Windows ZIP via CPack"
    VERBATIM
)

# This target never signs: it always builds an unsigned installer. Release
# signing is done exclusively through SignPath origin verification in CI
# (.github/workflows/ci-windows.yml, docs/signpath/), which invokes
# build_bootstrapper.ps1 directly with the already-signed MSI. A runner-local
# signature could never satisfy origin verification anyway.
set(SUNSHINE_BOOTSTRAPPER_SIGNPATH_ARGS -DisableSignPath)

# Build custom elevated installer EXE that wraps the generated MSI
add_custom_target(package_installer
    COMMAND powershell -NoProfile -ExecutionPolicy Bypass -File "${CMAKE_SOURCE_DIR}/packaging/windows/bootstrapper/build_bootstrapper.ps1" -BuildDir "${CMAKE_BINARY_DIR}" -FileVersion "${PROJECT_FILE_VERSION}" -MsiPath "${CMAKE_BINARY_DIR}/cpack_artifacts/Vibeshine.msi" ${SUNSHINE_BOOTSTRAPPER_SIGNPATH_ARGS}
    DEPENDS package_msi
    COMMENT "Building custom installer executable"
)
