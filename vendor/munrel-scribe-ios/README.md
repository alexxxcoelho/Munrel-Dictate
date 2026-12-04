# munrel-scribe-ios

A small, iOS-only Rust owner for an embedded, CPU-only Qwen3 GGUF model.
It performs no network requests, opens no server, spawns no inference process,
and provides no fallback to a hosted model. The host application owns model
acquisition, prompt construction, chunking, input/output guards and the job
admission lock.

## Pin and license

The untouched source subset in `vendor/llama.cpp` is from official
[llama.cpp b5092](https://github.com/ggml-org/llama.cpp/tree/d3bd7193ba66c15963fd1c59448f22019a8caf6e),
commit `d3bd7193ba66c15963fd1c59448f22019a8caf6e`.
Qwen's [local llama.cpp documentation](https://github.com/QwenLM/Qwen3/blob/main/docs/source/run_locally/llama.cpp.md)
identifies b5092 as the first Qwen3-capable version. `UPSTREAM.json` records
the official archive URL, SHA-256 and hashes of every vendored file. The
original MIT license is retained in `vendor/llama.cpp/LICENSE`.

This is source only. No model weights, executable, compiled archive or build
cache is included. Updating the pin requires reviewing both the isolation
policy and source list; it is not an automatic download during a build.

## Isolation from transcribe.cpp

Both libraries contain incompatible ggml implementations. Hidden visibility
alone cannot prevent static linker collisions. Before a native build,
`tools/prepare_sources.py` verifies the original files against their hashes,
then generates a private source copy in Cargo's existing `OUT_DIR`:

- Owned function, type, namespace and helper identifiers receive the
  `munrel_scribe_ios_` prefix. C++ type names are included, so template and
  vtable symbols also become distinct.
- C/C++ literals, raw literals, comments and include paths stay unchanged.
  Identifier replacement handles token-pasting operands as well as normal
  declarations. The compiler's `format` attribute stays an attribute.
- The generated prefix header translates the small bridge's API references;
  vendor code is rewritten directly, so aliases do not leak into system
  headers and corrupt libc++ declarations.

`build.rs` builds one static CPU archive and **must pass**
`tools/audit_symbols.py` before emitting Rust link instructions. The actual
Mach-O global definitions must contain the private prefix, except for weak
standard-library/compiler definitions. Unprefixed references to owned APIs
also fail the audit. Every prefixed undefined reference must also have a
definition in the same archive, including across object members; this catches
a missing manual CMake source before a Rust build that only type-checks can
pass. The gate is intentionally conservative: an unfamiliar compiler or libc++
weak-symbol spelling may require a reviewed, narrow allowlist addition after a
real build; it must never be bypassed to get a link. An unrecognized symbol
record or empty audit fails closed. This artifact gate is necessary even when
source tests pass.

Only the pinned CPU source list is built. Metal, Accelerate, BLAS, OpenMP,
dynamic backend loading and executable tools are absent. The new backend
therefore cannot register another Metal kernel bundle beside transcribe.cpp.
The build uses the selected iOS SDK/deployment target and existing Cargo
output directory, with at most two compiler jobs. Generated files are written only
when their content changes, so an audit-policy edit reuses native objects. It never adds Rust targets,
changes toolchains, chooses another target cache or wipes an existing cache.

## Rust contract

```rust,ignore
let mut engine = Engine::load(model_path, context_size)?;
let prompt_tokens = engine.token_count(prompt)?;
let result = engine.generate(prompt, max_tokens, deadline, cancel)?;
engine.shutdown();
```

The caller supplies its exact nonthinking Qwen3 prompt. Tokenization uses
`add_special=false` and `parse_special=true`. Greedy generation is bounded by
an absolute Rust `Instant` deadline and the caller's `AtomicBool` cancellation
flag, including CPU prompt/decode callbacks. The FFI never assumes that Rust
and C++ atomics have the same layout. Output exhaustion, timeout,
cancellation, malformed UTF-8 and decode errors return an error rather than
partial text. Only a model end-of-generation token completes successfully. A complete empty
result is permitted here; the caller's existing Scribe guard decides whether
that is appropriate for noise-only input or must retain substantive raw text.

The context is limited to 512–16384 tokens, output to 1–4096 tokens, and text
buffers to 1 MiB. Prompt plus output budget must fit the context. Loading
accepts the Qwen3 architecture below one billion parameters; the host application must verify
the expected downloaded model and hash before calling it. Generation uses two
CPU threads. The engine is `Send` for unique transfer to a serialized worker;
it is not `Sync`. `Drop`/`shutdown` release its context and model weights.
Small isolated backend registration tables live for the process lifetime so
one owner's drop cannot invalidate another owner.

## Verification status

Run the source and isolation tests from the crate directory with:

```sh
python3 -m unittest discover -s tests -v
```

These tests verify deterministic source transformation, pinned hashes,
preservation of control-token literals, token-paste/type isolation and the
fail-closed symbol policy. They do not prove that the iOS C/C++ archive
compiles, that its final symbols pass the artifact audit, or that the model
runs correctly on a device. Device inference and resource release must be
verified on hardware with a native build that retains the archive audit.
