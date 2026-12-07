# Munrel patches on transcribe-cpp-sys 0.5.2

Pristine source: crates.io `transcribe-cpp-sys` 0.5.2 (sha256
`b6d94c272d5610ec0cc79ada0ad4c18ec7d265196eedd8f811781bb101e8dc7b`, checked
against the sparse index). Dropped from the previous vendored copy: the anti-repetition
guard (`loop_guard.h`) and the Voxtral pre-tokenizer fix, both upstream now.
Cargo.lock and .cargo_vcs_info.json were removed.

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
   without decoding text.

To re-vendor: extract the new crate here, re-apply the three hunks (grep for
"Munrel patch" / `CMAKE_MAKE_PROGRAM`).
