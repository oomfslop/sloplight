# PE fixtures exercise the Windows ZIP on any host, without an SDK or
# linking the application. Register when the small fixture toolchain is present.
find_program(SUNSHINE_TEST_PORTABLE_PYTHON NAMES python3 python)
find_program(SUNSHINE_TEST_PORTABLE_CLANG NAMES clang)
find_program(SUNSHINE_TEST_PORTABLE_LINK NAMES lld-link)
if(SUNSHINE_TEST_PORTABLE_PYTHON AND SUNSHINE_TEST_PORTABLE_CLANG AND SUNSHINE_TEST_PORTABLE_LINK)
    foreach(_architecture IN ITEMS AMD64 ARM64)
        add_test(NAME test_component_windows_portable_packaging_${_architecture}
            COMMAND "${SUNSHINE_TEST_PORTABLE_PYTHON}"
                "${SUNSHINE_TEST_REPOSITORY_ROOT}/tests/integration/test_windows_portable_packaging.py"
                --architecture ${_architecture}
                --clang "${SUNSHINE_TEST_PORTABLE_CLANG}" --link "${SUNSHINE_TEST_PORTABLE_LINK}")
        set_tests_properties(test_component_windows_portable_packaging_${_architecture} PROPERTIES
            LABELS "component;packaging" TIMEOUT 180)
    endforeach()
endif()

# Native CMD execution complements archive/PE checks. Wine runs are explicit
# developer probes, since a sandbox may forbid Wine's local Unix sockets.
if(CMAKE_HOST_WIN32 AND SUNSHINE_TEST_PORTABLE_PYTHON AND
        SUNSHINE_TEST_PORTABLE_CLANG AND SUNSHINE_TEST_PORTABLE_LINK)
    find_file(SUNSHINE_TEST_PORTABLE_KERNEL32
        NAMES kernel32.lib libkernel32.a
        HINTS ENV LIB ${CMAKE_C_IMPLICIT_LINK_DIRECTORIES})
    if(SUNSHINE_TEST_PORTABLE_KERNEL32)
        add_test(NAME test_component_windows_portable_launcher
            COMMAND "${SUNSHINE_TEST_PORTABLE_PYTHON}"
                "${SUNSHINE_TEST_REPOSITORY_ROOT}/tests/integration/test_windows_portable_launcher.py"
                --repository "${SUNSHINE_TEST_REPOSITORY_ROOT}"
                --clang "${SUNSHINE_TEST_PORTABLE_CLANG}" --link "${SUNSHINE_TEST_PORTABLE_LINK}"
                --kernel32 "${SUNSHINE_TEST_PORTABLE_KERNEL32}")
        set_tests_properties(test_component_windows_portable_launcher PROPERTIES
            LABELS "component;packaging" TIMEOUT 180)
    endif()
endif()
