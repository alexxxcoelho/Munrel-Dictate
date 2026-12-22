# Munrel Dictate

**Dictation that runs on your machine: press a key, speak, the text lands in the
app you are already using — no subscription, and your voice never leaves your computer.**

[![Licence: AGPL-3.0-only](https://img.shields.io/badge/licence-AGPL--3.0--only-blue.svg)](LICENSE)
[![CI](https://github.com/alexxxcoelho/Munrel-Dictate/actions/workflows/ci.yml/badge.svg)](https://github.com/alexxxcoelho/Munrel-Dictate/actions/workflows/ci.yml)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Windows-lightgrey.svg)](#install)

## Why

- **Offline by default.** Audio is captured, transcribed and cleaned up on your
  own machine. The app makes no network request unless you ask for one.
- **No account needed.** Install a model and dictate. An account is only asked
  for when you choose Munrel's managed AI.
- **Local models.** At first launch you pick a speech model from the Munrel
  catalogue, which offers the leading open models: **Cohere Transcribe** (our
  recommendation: it is clearly the most accurate), NVIDIA Parakeet and Canary,
  OpenAI Whisper, Mistral Voxtral, IBM Granite Speech, Qwen3-ASR and Moonshine.
  Once a model is downloaded it works on a plane, in a train, behind a
  corporate proxy, with Wi-Fi off.
- **Open source, AGPL.** You can read what happens to your voice, build it
  yourself, and fork it. No telemetry is on by default.
- **Dictation that comes out clean.** Raw transcription is never what you
  meant to write. Scribe, our own cleanup model, is included and runs
  locally: it turns what you said into what you wanted to read
  ([below](#scribe-cleanup)).

## Install

**macOS — DMG**

Download `Munrel-Dictate-<version>-arm64.dmg` from the
[releases page](https://github.com/alexxxcoelho/Munrel-Dictate/releases), open
it, drag *Munrel Dictate* to *Applications*. macOS asks for microphone access on
first use, and for Accessibility so the global shortcut can paste into the app
you are using. Those two prompts are the only permissions it needs, and both
can be revoked in System Settings.

Requires a Mac with Apple silicon (M1 or later).

**Windows — installer**

Download `Munrel-Dictate-<version>-setup.exe` from the
[releases page](https://github.com/alexxxcoelho/Munrel-Dictate/releases) and run
it. It installs for your user only, without administrator rights, under
`%LOCALAPPDATA%\Programs\Munrel Dictate`. Windows asks for microphone access on
first use. Uninstalling keeps your history unless you tick « also delete my
history ».

Requires 64-bit Windows (x64).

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

You have certainly dictated before, and you know the result: it is never
quite what you said, the « uh »s are all there, you changed your mind halfway
through a sentence and both versions are in, and the whole thing is a mess to
reread. What you say and what you want to read are two different registers.

**Scribe** fixes that. It is a small cleanup model we trained ourselves, on
pairs of raw dictation and the text the speaker actually meant. It is included
and runs locally, and one switch, **Nettoyage Scribe**, applies it to
every dictation:

- filler words, hesitations and false starts removed;
- self-corrections applied: « Thursday, no sorry Friday » keeps Friday;
- punctuation and casing put back;
- numbers written in digits;
- a spoken enumeration (« first… then… finally ») turned into a list.

Your wording and your tone stay: Scribe cleans up, it does not rewrite. It
works in French and English. The weights are on Hugging Face:
[MunrelScribe-Nano-fr](https://huggingface.co/flowcorp-ch/MunrelScribe-Nano-fr)
and [MunrelScribe-Nano-en](https://huggingface.co/flowcorp-ch/MunrelScribe-Nano-en),
under the Munrel Scribe Model Licence (`LICENSE-MODELS.md`). How it is trained
and evaluated: [github.com/alexxxcoelho/munrel-scribe](https://github.com/alexxxcoelho/munrel-scribe).

The small Scribe model follows a fixed control line, not free instructions: it
does not translate, summarise or change the register on request. A guard
compares its output with what you said and keeps the recognised text whenever
something was lost or added. Both versions stay in the history. Details in
`docs/ARCHITECTURE.md`.

## Optional AI presets & Speak-to-Edit

Online AI presets are **off by default** (`Nettoyage local (Scribe)` stays the
default, 100% offline). When you explicitly enable a formatting preset (`E-mail`,
`Message`, `Résumé`, `Traduction`, or a custom instruction) or Speak-to-Edit:

- you choose the connection: a local OpenAI-compatible HTTP server (Ollama, LM
  Studio, llama-server), a personal API key (OpenAI-compatible, Anthropic, or
  OpenRouter), Z.ai, ChatGPT OAuth PKCE, or your Munrel account (Wallet or
  included Munrel AI);
- **only transcript text (or selected text for Speak-to-Edit) is ever sent —
  never voice audio**;
- if the chosen provider fails (offline, timeout, 401/402, empty balance, or
  rate limit), Munrel Dictate keeps the locally cleaned Scribe text with a
  non-destructive notice and never silently switches to another provider.

## About Munrel

Munrel Dictate is a small showcase: one piece of **Munrel**, our complete
productivity workspace, made into a free app of its own. Munrel is, all in one
place:

- **A document editor in the spirit of Notion**, without the AI add-on
  subscription: bring your own key, bring your own API, use the models you
  choose.
- **A capture tool** at least as powerful as the dedicated ones: your screen,
  your meetings, your voice.
- **A workflow engine you can drive by voice**: describe what you want done,
  out loud, and Munrel builds and runs it.
- **A shared workspace** for your team.
- **One place for all your AI work**: your chats with different AI agents, and
  coding harnesses such as Claude Code, Codex or Pi, side by side.
- **Remember** (coming soon): a personal memory that keeps what you saw, said
  and did, so you never forget anything again.

Dictation with Scribe cleanup is built in. If you only want your voice to
become clean text, you are already in the right app; if you want the rest,
start at [munrel.com](https://munrel.com).

## Privacy in one paragraph

By default, audio, transcripts, history and models never leave your device.
Optional AI presets and Speak-to-Edit are **off by default**; when you turn
one on, **only text** is sent to the AI provider you selected — never voice
audio — with automatic fallback to local Scribe text on error. The other things
that can reach the network are: the public model catalogue and the models you
download from it, checking for updates (automatic, can be turned off in
Settings › About), an anonymous install count (a random identifier, the version
and the system, once a day; announced during the setup, can be turned off in
Settings › Account), your account if you choose to have one (signing in, one
session check at each launch, and refreshing account summary on
demand/return), and telemetry if you turn it on yourself. Telemetry is **off by default**;
when you turn it on it sends event names and timings — never audio, never text,
never a transcript. The full statement, including retention and your GDPR/nLPD
rights, is `docs/PRIVACY.md`.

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
- **Speech-recognition models** each keep their own licence, shown in the
  catalogue before you download: for example Cohere Transcribe is Apache-2.0,
  NVIDIA's Parakeet and Canary models are CC BY 4.0, OpenAI's Whisper models
  are MIT. Attributions are in `NOTICE`.
- **Third-party components**: `THIRD_PARTY_LICENSES.md`. Note that Slint is used
  under its GPL-3.0-only option, which is compatible with the AGPL.

Attribution: **Powered by Munrel** appears in the About page. Under section 7(b)
of the AGPL, that attribution must stay visible in any modified version you
distribute — see `NOTICE`.

## Contributing

See `CONTRIBUTING.md`. Every contribution needs the CLA (`CLA.md`) because the
project is dual-licensed. Security reports go to `SECURITY.md`, never to a
public issue.

Powered by Munrel — https://munrel.com
