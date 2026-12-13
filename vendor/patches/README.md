# Patched third-party crates

Copies of crates.io releases with small local fixes, wired through
`[patch.crates-io]` in the root `Cargo.toml`. Each keeps its own licence (see
its folder); the edits are marked in the sources.

| Crate | Version | Why |
|---|---|---|
| `rdev` | 0.5.3 | macOS: key events no longer resolve the key name on the listener thread (recent macOS asserts main-thread use of the input-source API), and the right Control key is mapped (`ControlRight`). Windows: `grab` uses Raw Input (`RIDEV_INPUTSINK` on an `HWND_MESSAGE` sink) instead of low-level hooks, splits left/right modifiers by scan code and extended flag, and drops synthetic AltGr Left Ctrl events. |
| `transcribe-cpp-sys` | 0.6.0 | Windows: `CMAKE_MAKE_PROGRAM` is forwarded to CMake and to the nested Vulkan shader generator; `TRANSCRIBE_CPP_DISABLE_SHORT_JUNCTION` skips the short-path junction. macOS: ggml's Metal teardown no longer aborts when a model is still loaded at exit (every Quit crashed). Whisper: multilingual checkpoints also expose `TRANSCRIBE_ROLE_LANGID`. Details in its `MUNREL-PATCHES.md`. |
| `i-slint-compiler`, `i-slint-core`, `i-slint-common` | 1.19.1 | `StyledText` gets a `line-height-factor` property (the change proposed upstream in slint-ui/slint#14666) and `select-between()` / `selected-text()`, so that a selection can span several texts. While selecting, the wheel and the view edges scroll the enclosing `Flickable`. All three must match the `slint` version exactly. |
| `accesskit_macos` | 0.27.2 | macOS accessibility (through Slint): when the adapter's state or its tree is already borrowed, as with an accessibility query arriving re-entrantly or a window becoming key mid-query, the update is skipped instead of panicking inside an AppKit callback, which aborted the app. Details in its `MUNREL-PATCHES.md`. |

Drop a patch once its fix ships upstream.
