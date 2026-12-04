# Patched third-party crates

Copies of crates.io releases with small local fixes, wired through
`[patch.crates-io]` in the root `Cargo.toml`. Each keeps its own licence (see
its folder); the edits are marked in the sources.

| Crate | Version | Why |
|---|---|---|
| `rdev` | 0.5.3 | macOS: key events no longer resolve the key name on the listener thread (recent macOS asserts main-thread use of the input-source API), and the right Control key is mapped (`ControlRight`). |
| `transcribe-cpp-sys` | 0.5.2 | Windows: `CMAKE_MAKE_PROGRAM` is forwarded to CMake and to the nested Vulkan shader generator; `TRANSCRIBE_CPP_DISABLE_SHORT_JUNCTION` skips the short-path junction. Details in its `MUNREL-PATCHES.md`. |
| `i-slint-compiler`, `i-slint-core` | 1.19.1 | `StyledText` gets a `line-height-factor` property (the change proposed upstream in slint-ui/slint#14666). Both must match the `slint` version exactly. |

Drop a patch once its fix ships upstream.
