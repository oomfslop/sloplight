# windows specific dependencies

# MinHook setup - use installed minhook for AMD64, otherwise download minhook-detours for ARM64
if(CMAKE_SYSTEM_PROCESSOR MATCHES "AMD64")
    # Make sure MinHook is installed for x86/x64
    find_library(MINHOOK_LIBRARY libMinHook.a REQUIRED)
else()
    # Download pre-built minhook-detours for ARM64
    message(STATUS "Downloading minhook-detours pre-built binaries for ARM64")
    include(FetchContent)

    FetchContent_Declare(
        minhook-detours
        URL      https://github.com/m417z/minhook-detours/releases/download/v1.0.6/minhook-detours-1.0.6.zip
        URL_HASH SHA256=E719959D824511E27395A82AEDA994CAAD53A67EE5894BA5FC2F4BF1FA41E38E
    )
    FetchContent_MakeAvailable(minhook-detours)

    set(_MINHOOK_DLL
        "${minhook-detours_SOURCE_DIR}/Release/minhook-detours.ARM64.Release.dll"
        CACHE INTERNAL "Path to minhook-detours DLL")
    set(MINHOOK_LIBRARY "${minhook-detours_SOURCE_DIR}/Release/minhook-detours.ARM64.Release.lib")
endif()
