cmake_minimum_required(VERSION 3.20)
project(munrel_scribe_ios_native LANGUAGES C CXX)
if(NOT CMAKE_SYSTEM_NAME STREQUAL "iOS" AND NOT CMAKE_SYSTEM_NAME STREQUAL "Android")
  message(FATAL_ERROR "This private embedded backend is iOS/Android-only")
endif()
if(NOT DEFINED SCRIBE_ISOLATED_SOURCE)
  message(FATAL_ERROR "SCRIBE_ISOLATED_SOURCE must point to the verified generated source copy")
endif()
set(V "${SCRIBE_ISOLATED_SOURCE}")
# Exact CPU source set from the pinned upstream src/CMakeLists and ggml/src.
# No Metal, Accelerate, OpenMP, BLAS, dynamic backend loading or network code.
set(LLAMA_SOURCES
  llama.cpp llama-adapter.cpp llama-arch.cpp llama-batch.cpp llama-chat.cpp
  llama-context.cpp llama-grammar.cpp llama-graph.cpp llama-hparams.cpp
  llama-impl.cpp llama-io.cpp llama-kv-cache.cpp llama-memory.cpp llama-mmap.cpp
  llama-model-loader.cpp llama-model.cpp llama-quant.cpp llama-sampling.cpp
  llama-vocab.cpp unicode-data.cpp unicode.cpp)
list(TRANSFORM LLAMA_SOURCES PREPEND "${V}/src/")
set(GGML_SOURCES ggml.c ggml-alloc.c ggml-backend.cpp ggml-opt.cpp
  ggml-threading.cpp ggml-quants.c gguf.cpp ggml-backend-reg.cpp
  ggml-cpu/ggml-cpu.c ggml-cpu/ggml-cpu.cpp ggml-cpu/ggml-cpu-aarch64.cpp
  ggml-cpu/ggml-cpu-hbm.cpp ggml-cpu/ggml-cpu-quants.c ggml-cpu/ggml-cpu-traits.cpp
  ggml-cpu/amx/amx.cpp ggml-cpu/amx/mmq.cpp ggml-cpu/binary-ops.cpp
  ggml-cpu/unary-ops.cpp ggml-cpu/vec.cpp ggml-cpu/ops.cpp)
list(TRANSFORM GGML_SOURCES PREPEND "${V}/ggml/src/")
add_library(munrel_scribe_ios_native STATIC bridge.cpp ${LLAMA_SOURCES} ${GGML_SOURCES})
target_compile_features(munrel_scribe_ios_native PRIVATE c_std_11 cxx_std_17)
target_compile_definitions(munrel_scribe_ios_native PRIVATE GGML_USE_CPU GGML_SCHED_MAX_COPIES=4)
if(CMAKE_SYSTEM_NAME STREQUAL "iOS")
  target_compile_definitions(munrel_scribe_ios_native PRIVATE _DARWIN_C_SOURCE)
else()
  target_compile_definitions(munrel_scribe_ios_native PRIVATE _GNU_SOURCE)
endif()
target_include_directories(munrel_scribe_ios_native PRIVATE
  "${V}" "${V}/include" "${V}/src" "${V}/ggml/include" "${V}/ggml/src" "${V}/ggml/src/ggml-cpu")
set_target_properties(munrel_scribe_ios_native PROPERTIES
  POSITION_INDEPENDENT_CODE ON C_VISIBILITY_PRESET hidden CXX_VISIBILITY_PRESET hidden
  VISIBILITY_INLINES_HIDDEN YES ARCHIVE_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}")
install(TARGETS munrel_scribe_ios_native ARCHIVE DESTINATION lib)

# Multi-config generators must produce the same path audited by build.rs.
foreach(CONFIG DEBUG RELEASE RELWITHDEBINFO MINSIZEREL)
  set_target_properties(munrel_scribe_ios_native PROPERTIES ARCHIVE_OUTPUT_DIRECTORY_${CONFIG} "${CMAKE_BINARY_DIR}")
endforeach()
