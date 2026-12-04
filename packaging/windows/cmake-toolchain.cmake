# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# CMake toolchain file for the Windows build of the speech engine
# (transcribe.cpp and ggml, built by the `cmake` crate with Ninja).
# The CI sets CMAKE_TOOLCHAIN_FILE to this file (.github/actions/windows-build-env).
#
# 1. No compiler cache: ggml looks for ccache/sccache and wraps cl.exe with it,
#    which breaks MSVC's shared PDB writes under parallel Ninja jobs (C1041).
# 2. Release C runtime (/MD) for every configuration: ONNX Runtime ships
#    prebuilt against /MD only, and a debug-profile CMake build would otherwise
#    pick /MDd and fail to link with it (LNK2038 runtime mismatch).

set(GGML_CCACHE OFF CACHE BOOL "No compiler cache with MSVC and Ninja" FORCE)

if(POLICY CMP0091)
  cmake_policy(SET CMP0091 NEW)
endif()
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreadedDLL" CACHE STRING "Release C runtime (/MD)" FORCE)
