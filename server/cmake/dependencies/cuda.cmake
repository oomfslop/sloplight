# The CUDA compiler for the kernels in crates/server
if(SUNSHINE_REQUIRE_CUDA_PASCAL AND NOT SUNSHINE_ENABLE_CUDA)
    message(FATAL_ERROR "Pascal-compatible release packages require SUNSHINE_ENABLE_CUDA=ON.")
endif()
set(CUDA_FOUND OFF)
if(SUNSHINE_ENABLE_CUDA)
    include(CheckLanguage)
    check_language(CUDA)

    if(CMAKE_CUDA_COMPILER)
        set(CUDA_FOUND ON)
        enable_language(CUDA)

        include("${CMAKE_CURRENT_LIST_DIR}/cuda_architectures.cmake")
        set(SUNSHINE_NVCC_FLAGS ${CMAKE_CUDA_FLAGS} -O3 -DNDEBUG -std=c++17)
        if(CMAKE_CUDA_HOST_COMPILER)
            list(APPEND SUNSHINE_NVCC_FLAGS "-ccbin=${CMAKE_CUDA_HOST_COMPILER}")
        endif()
        foreach(_cuda_architecture IN LISTS CMAKE_CUDA_ARCHITECTURES)
            list(APPEND SUNSHINE_NVCC_FLAGS
                    "--generate-code=arch=compute_${_cuda_architecture},code=[compute_${_cuda_architecture},sm_${_cuda_architecture}]")
        endforeach()
        list(JOIN SUNSHINE_NVCC_FLAGS " " SUNSHINE_NVCC_FLAGS)
    elseif(CUDA_FAIL_ON_MISSING OR SUNSHINE_REQUIRE_CUDA_PASCAL)
        message(FATAL_ERROR
                "CUDA not found.
                If this is intentional, set '-DSUNSHINE_ENABLE_CUDA=OFF' or '-DCUDA_FAIL_ON_MISSING=OFF'"
        )
    endif()
endif()
