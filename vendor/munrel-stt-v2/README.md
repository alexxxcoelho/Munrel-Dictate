# munrel-stt-v2

Autonomous transcription pipeline prototype. It is intentionally not connected to any host
application, network service, or microphone capture. Its CLI does execute the real local model runtimes.

The crate provides:

- an exact append-only mono `f32`/16 kHz timeline;
- overlapping decode-window views with context, eligible, and unstable zones;
- lexical plus absolute-time alignment of word hypotheses;
- a rolling hypothesis that remains wholly replaceable while its source audio is
  still inside the model window;
- an immutable prefix only after its audio physically leaves that window;
- observation-only endpointing with hysteresis, pre/post-roll, and immediate Stop flush;
- `VadBatchSession`, a reusable VAD-driven batch pipeline that owns replaceable
  previews, 12-second acoustic grouping, one-second deferred audio boundaries,
  hard cuts for continuous speech, permanent segment commits, and bounded Stop flush;
- a real Silero v5 recurrent VAD adapter;
- distinct native-streaming and incremental-batch contracts;
- a local typed model registry with Whisper and Parakeet/Nemotron descriptors.
- a real `whisper-rs`/whisper.cpp incremental-batch adapter with timestamped words;
- a real `parakeet-rs` Nemotron 3.5 cache-aware streaming adapter;
- a real `parakeet-rs` Cohere Transcribe offline multilingual adapter;
- WAV decoding, downmixing, and deterministic resampling to mono 16 kHz.

The default numeric policies are starting points, not quality claims. They require corpus
calibration before any application integration.

```sh
cargo test -p munrel-stt-v2
```

The validated Whisper CLI is a thin `VadBatchSession` consumer and does not stitch overlapping
decoder text. Silero observations are mean-aggregated over 200 ms and produce small acoustic
boundaries; those audio spans are grouped into model-sized utterances. A preview replaces the
complete open utterance, only a closed utterance becomes permanent, and Stop decodes only the
residual span through the last observed speech plus post-roll. Adjacent permanent segments own
contiguous, non-overlapping audio even though their decoder inputs overlap; no text hypotheses are
stitched or deduplicated. The Nemotron runtime keeps its
encoder/transducer caches for the life of a stream and accepts arbitrary PCM deltas.

`parakeet-rs 0.3.7` does not expose a model-level end-of-stream primitive. `finish()` is
therefore explicit but best-effort: it pads the incomplete model chunk and submits a
configurable number of silent lookahead chunks. `ParakeetFinishState` reports the exact
synthetic sample count and states that upstream finalization is not guaranteed.
