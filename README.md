# Munrel Dictate

**Dictation that runs on your machine: press a key, speak, the text lands in the
app you are already using — no subscription, and your voice never leaves your computer.**

[![Licence: AGPL-3.0-only](https://img.shields.io/badge/licence-AGPL--3.0--only-blue.svg)](LICENSE)
[![CI](https://github.com/alexxxcoelho/Munrel-Dictate/actions/workflows/ci.yml/badge.svg)](https://github.com/alexxxcoelho/Munrel-Dictate/actions/workflows/ci.yml)
[![Platforms](https://img.shields.io/badge/platforms-macOS-lightgrey.svg)](#install)

## Why

- **Offline by default.** Audio is captured, transcribed and cleaned up on your
  own machine. The app makes no network request unless you ask for one.
- **Local models.** At first launch the app installs a speech model from the
  Munrel catalogue (NVIDIA's multilingual Parakeet TDT 0.6B v3 is recommended).
  Once installed it works on a plane, in a train, behind a corporate proxy,
  with Wi-Fi off.
- **A free account, nothing more.** You create (or sign in to) a free Munrel
  account at first launch; it also unlocks the model catalogue. Your
  dictations stay on your computer: dictating needs no network.
- **Open source, AGPL.** You can read what happens to your voice, build it
  yourself, and fork it. No telemetry is on by default.
- **Small and narrow.** It dictates. It does not try to be an assistant,
  a workflow engine or a second brain.

## Install

**macOS — DMG**

Download `Munrel-Dictate-<version>-arm64.dmg` from the
[releases page](https://github.com/alexxxcoelho/Munrel-Dictate/releases), open
it, drag *Munrel Dictate* to *Applications*. macOS asks for microphone access on
first use, and for Accessibility so the global shortcut can paste into the app
you are using. Those two prompts are the only permissions it needs, and both
can be revoked in System Settings.

Requires a Mac with Apple silicon (M1 or later).

**Windows**

Not released yet: v0.1.0 ships for macOS only. The code builds on Windows
(see below), and a signed installer will follow in a later release.

**Build from source**

```sh
git clone https://github.com/alexxxcoelho/Munrel-Dictate.git
cd Munrel-Dictate
./scripts/fetch-default-model.sh --manifest assets/models/vad-model.json   # the voice-activity detector
cargo run --release                  # the onboarding installs a speech model
```

You need Rust stable and CMake (the speech engine, transcribe.cpp, is built
from source). macOS: the Xcode command line tools. Windows: Visual Studio's
C++ build tools (with Ninja) and the [Vulkan SDK](https://vulkan.lunarg.com/),
run from a "x64 Native Tools" prompt; Git Bash runs the fetch scripts. The
`Cargo.lock` is committed: `cargo build --locked` gets the exact versions the
CI tests. No build step needs a secret. Full dependency and licence details are
in `THIRD_PARTY_LICENSES.md`.

## Scribe cleanup

Dictation is never just transcription: what you say and what you want to read
are two different registers. One switch, **Nettoyage Scribe**, runs a local
cleanup pass on every dictation: filler words and false starts removed, a
self-correction applied (« Thursday, no sorry Friday » keeps Friday), numbers
in digits, punctuation and casing fixed, and a spoken enumeration (« first…
then… finally ») turned into a bulleted list. Your wording and your tone stay.

The small Scribe model follows a fixed control line, not free instructions: it
does not translate, summarise or change the register on request. A guard
compares its output with what you said and keeps the recognised text whenever
something was lost or added. Both versions stay in the history. Details in
`docs/ARCHITECTURE.md`.

## Honest comparison

The alternatives below are good products with different trade-offs. This table
only states what their public documentation says as of **2026-12** — check the
vendor's own site before deciding, and read "based on public information" as
"verify it yourself".

| | Munrel Dictate | Wispr Flow | Superwhisper | macOS Dictation |
|---|---|---|---|---|
| Processing location | Local only (installed model) | Cloud-first; vendor states audio is processed on its servers | Local models on-device; cloud options exist | Local on recent OS versions; accuracy depends on device and language |
| Account required | Yes, free; dictations stay local | Yes, the product is account-based | No for local use | No |
| Source available | Yes, AGPL-3.0-only | No | No | No |
| Bring your own model | Yes (local Whisper-family models) | No | Yes (local models) | No |
| Cleanup / rewriting | Yes, one local cleanup (on / off) | Yes, AI rewriting as a core feature | Yes, modes with rewriting | No |
| Works fully offline | Yes | No, per its cloud-based design | Yes with local models | Partly; some features need the network |
| Platforms | macOS (Windows to come) | macOS, Windows, iOS | macOS | Apple platforms |
| Licence model | Free and open source; paid commercial licence only for closed-source distribution | Subscription | Free tier + paid licence | Included with the OS |

Where the table says "per its public documentation", that is the vendor's own
description, not a measurement we ran. We have not benchmarked word error rates
against any of them and we publish no accuracy numbers.

## What Munrel Dictate does NOT do

This is the important half of the pitch.

- **No workflows.** It does not chain tools, watch folders or run your day.
- **No memory.** It does not remember facts about you or build a profile.
- **No assistant.** It does not answer questions, search the web, or act on
  your behalf.
- **No meeting recorder, no speaker diarisation, no summarisation of calls.**
- **No cloud sync of your transcripts.** Your history stays in a database on
  your machine.
- **No mobile app.** macOS only for now; Windows is to come.

If you want the assistant, the workflows and the memory, that is **Munrel**, a
different product: https://munrel.com — see [Passer à Munrel](#passer-à-munrel)
below.

## Privacy in one paragraph

Audio, transcripts, history and models never leave your device. Four things can
reach the network: your account (signing in, then one session check at each
launch), downloading a catalogue model, checking for updates (on request, or
daily if you turn that on), and telemetry if you turn it on yourself. Telemetry is **off by default**; when you turn it
on it sends event names and timings — never audio, never text, never a
transcript. The full statement, including retention and your GDPR/nLPD rights,
is `docs/PRIVACY.md`.

## Licence

- **Code**: `AGPL-3.0-only`, see `LICENSE`. If you distribute a closed-source
  product, an App Store build, or a commercial service built on this code
  without releasing your source, you need the commercial licence:
  `COMMERCIAL.md`.
- **Scribe cleanup model**: the Munrel Scribe Model Licence,
  `LICENSE-MODELS.md` — free through this app (including at work), for research
  and for personal use; integrating or redistributing the weights in another
  product requires a licence; attribution is required. Fine-tuned from
  Qwen3-0.6B (Apache-2.0).
- **Speech-recognition models** keep their own licence: Parakeet
  TDT 0.6B v3 and the Canary models are by NVIDIA under CC BY 4.0, Whisper
  models are MIT (OpenAI). Attributions are in `NOTICE`.
- **Third-party components**: `THIRD_PARTY_LICENSES.md`. Note that Slint is used
  under its GPL-3.0-only option, which is compatible with the AGPL.

Attribution: **Powered by Munrel** appears in the About page. Under section 7(b)
of the AGPL, that attribution must stay visible in any modified version you
distribute — see `NOTICE`.

## Passer à Munrel

Munrel Dictate is the dictation tool. **Munrel** is the desktop assistant that
adds workflows, memory and an assistant on top of the same local-first
foundations — [munrel.com](https://munrel.com). If you want more than dictation,
start there. If you only want your voice to become text, you are already in the
right app.

## Contributing

See `CONTRIBUTING.md`. Every contribution needs the CLA (`CLA.md`) because the
project is dual-licensed. Security reports go to `SECURITY.md`, never to a
public issue.

Powered by Munrel — https://munrel.com
