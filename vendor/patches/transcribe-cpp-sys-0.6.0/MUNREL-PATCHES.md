# Munrel patches on transcribe-cpp-sys 0.6.0

Pristine source: crates.io `transcribe-cpp-sys` 0.6.0 (sha256
`7f20aca77f01e07a7080ee850286b03518e65514b7478348287d2c7a7c69473e`, checked
against the sparse index). Cargo.lock and .cargo_vcs_info.json were removed.

Two Windows build fixes remain (rebased from the previous vendored copy):

1. `bindings/rust/sys/build.rs` — forward `CMAKE_MAKE_PROGRAM` to the configure
   cache on Windows (Ninja lives inside Visual Studio, not on PATH), and honor
   `TRANSCRIBE_CPP_DISABLE_SHORT_JUNCTION` to skip the short-path junction.
2. `ggml/src/ggml-vulkan/CMakeLists.txt` — pass `CMAKE_MAKE_PROGRAM`, the C and
   C++ compilers to the nested `vulkan-shaders-gen` ExternalProject.

One macOS runtime fix:

3. `ggml/src/ggml-metal/ggml-metal-device.m`, `ggml_metal_rsets_free` — the
   `GGML_ASSERT([rsets->data count] == 0)` becomes an early return. AppKit's Quit
   calls `exit()` without returning to Rust, so a loaded model is still alive when
   ggml's static device list is destroyed, and the assert aborted every quit
   (« quit unexpectedly », Dictate 0.2.0). At exit the sets are left to the OS.

One Whisper language identification addition:

4. `src/arch/whisper/{whisper.h,model.cpp,decoder.cpp,bin_load.cpp}` — expose
   `TRANSCRIBE_ROLE_LANGID` alongside `TRANSCRIBE_ROLE_ASR` on multilingual
   Whisper checkpoints (`.en` checkpoints stay `ASR`-only). Running through
   `transcribe_langid_run` computes Whisper log-mel, runs the encoder, and runs
   a single `<|sot|>` decoder prefill step to return language-token logits
   without decoding text. Installed during the header load phase so
   `metadata_only` loads report the role as well.

One Windows runtime fix:

5. `bindings/rust/sys/build.rs` — pin the Windows x86_64 CPU floor to AVX2
   (`GGML_NATIVE=OFF`, AVX-512 off), so the binary never follows the build
   machine's CPU (crash `0xc000001d` on CPUs without AVX-512).

To re-vendor: extract the new crate here, re-apply the five hunks (grep for
"Munrel patch" / `CMAKE_MAKE_PROGRAM` / `install_langid_labels_and_roles`).
