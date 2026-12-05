# Munrel Scribe Model Licence

This licence covers **only the Scribe model weights** distributed by Munrel —
the small text models that clean up a raw transcript (files currently named
`MunrelScribe-*`, served as `.gguf`). It does **not** cover:

- the application code: `AGPL-3.0-only` with an optional commercial licence,
  see `LICENSE` and `COMMERCIAL.md`;
- the speech-recognition models: they keep their upstream licence, see
  section 2;
- the inference engines (`llama.cpp`, `transcribe.cpp`): they keep their own
  licence, see `NOTICE`.

Identifier used in model metadata: `LicenseRef-Munrel-Scribe-Model`.

## 1. Definitions

- **Weights**: the Scribe parameter files (`.gguf`, `.safetensors` and
  equivalents) and the metadata files that describe them, in any version
  Munrel publishes under this licence.
- **Official Munrel apps**: the applications Munrel distributes itself —
  Munrel Dictate and Munrel — as built and published by Munrel.
- **Third-party product or service**: any software, device, hosted service or
  API other than the official Munrel apps.

## 2. Speech-recognition models keep their upstream licence

Munrel Dictate bundles or offers for download speech-recognition models made
by others. This document does not apply to them; their own licence does, and
its attribution is **required**:

| Model | Author | Licence | Required attribution |
|---|---|---|---|
| Cohere Transcribe (recommended, catalogue) | Cohere | Apache-2.0 | the Apache-2.0 notice of `CohereLabs/cohere-transcribe-03-2026` — https://huggingface.co/CohereLabs/cohere-transcribe-03-2026 |
| Parakeet TDT 0.6B v3 (catalogue) | NVIDIA | CC-BY-4.0 | "Parakeet TDT 0.6B v3 by NVIDIA, licensed under CC BY 4.0 — https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3" |
| Canary models (catalogue) | NVIDIA | CC-BY-4.0 | "Canary by NVIDIA, licensed under CC BY 4.0", with a link to the model page |
| Whisper models (catalogue) | OpenAI | MIT | the MIT copyright notice of `openai/whisper` |

The exact file, size, checksum and licence of each model are listed in the
catalogue and in `assets/models/default-model.json`. Converted files (GGUF,
ONNX) keep the licence of the model they were converted from. Munrel Dictate
shows these attributions in `NOTICE` and on its About page.

## 3. Base model

Scribe is a fine-tune of **Qwen3-0.6B**, © 2024 Alibaba Cloud, licensed under
the **Apache License 2.0** (https://huggingface.co/Qwen/Qwen3-0.6B). The
Apache-2.0 terms and notices of the base model continue to apply to it and are
kept with the weights. This licence adds conditions on Munrel's contribution;
it never grants more than the base model's licence allows.

## 4. Free uses

You may use the Weights free of charge:

1. **through the official Munrel apps**, for any purpose, **including at work
   and inside a company**: an end user who turns on Scribe cleanup in Munrel
   Dictate needs no other licence;
2. for **research**: benchmarking, evaluation, academic publication;
3. for **personal, non-commercial use**;
4. to **evaluate** them inside an organisation before asking for a licence.

## 5. Uses that require a paid licence

You need a written licence from Munrel (hello@munrel.com) to:

- **integrate** the Weights, modified or not, in a third-party product or
  service, whether or not that product is paid;
- **redistribute** the Weights as part of, or alongside, a third-party product
  or service (including a fork of Munrel Dictate distributed by someone else);
- **offer** the Weights, or their outputs, as a hosted service or API.

Small and non-profit uses are often licensed at no cost: ask first.

## 6. Attribution is required

Every use of the Weights outside the official Munrel apps must credit them as
**"Scribe by Munrel"**, with a link to this licence, in the place where the
product lists its credits (an About page, a NOTICE file, a model card). Keep
this licence and the base model's notices with any copy of the Weights.

## 7. Redistribution and modification

- **Unmodified Weights** may be shared for the free uses of section 4 (items 2
  to 4) only, together with this licence and the notices of section 3.
- **Modified Weights** (fine-tunes, quantisations, merges, distillations) may
  be made for research and personal use, but not redistributed without
  written permission from Munrel.

## 8. Earlier versions

Scribe weights that Munrel published **before** this licence under the Apache
License 2.0 remain under Apache-2.0 for those exact files. This licence applies
to the versions published with it.

## 9. No warranty, no liability

The Weights are provided **"as is", without warranty of any kind**, express or
implied, including merchantability, fitness for a particular purpose and
non-infringement. A cleanup model can drop or change words: do not rely on its
output for medical, legal, financial or safety-critical decisions without a
human reading it. To the maximum extent permitted by law, Munrel is not liable
for any claim, damage or loss arising from the use of the Weights.

## 10. Contact

- Licensing: hello@munrel.com
- Model card and questions: https://munrel.com

Powered by Munrel.
