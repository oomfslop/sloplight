# macos specific target definitions

add_custom_command(TARGET sunshine POST_BUILD
        COMMENT "Copying bundle resources to build tree"
        COMMAND "${CMAKE_COMMAND}" -E copy_if_different "${APPLE_PLIST_FILE}" "${SUNSHINE_APP}/Contents/Info.plist"
        COMMAND "${CMAKE_COMMAND}" -E copy_directory "${CMAKE_BINARY_DIR}/assets"
                "${SUNSHINE_APP}/Contents/Resources/assets"
        VERBATIM)
