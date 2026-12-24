find_package(Python3 REQUIRED COMPONENTS Interpreter)
execute_process(
    COMMAND "${Python3_EXECUTABLE}" "${CMAKE_CURRENT_LIST_DIR}/../../scripts/version.py" "${BUILD_VERSION}"
    OUTPUT_VARIABLE _version_lines
    COMMAND_ERROR_IS_FATAL ANY)
string(REGEX MATCHALL "[^\r\n]+" _version_lines "${_version_lines}")
foreach(_version_line IN LISTS _version_lines)
    message(STATUS "${_version_line}")
    string(REGEX MATCH "^([^=]+)=(.*)$" _ "${_version_line}")
    set(${CMAKE_MATCH_1} "${CMAKE_MATCH_2}")
endforeach()

# For crates/server/src/build_info.rs
list(APPEND SUNSHINE_BUILD_INFO
        "PROJECT_NAME=${PROJECT_NAME}"
        "PROJECT_VERSION=${PROJECT_VERSION_FULL}"
        "PROJECT_VERSION_PRERELEASE=${PROJECT_VERSION_PRERELEASE}"
        "PROJECT_VERSION_COMMIT=${GITHUB_COMMIT}"
        "PROJECT_VERSION_BRANCH=${PROJECT_VERSION_BRANCH}"
        "PROJECT_RELEASE_DATE=${PROJECT_RELEASE_DATE}")
