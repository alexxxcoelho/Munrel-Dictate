# Architecture

Munrel Dictate is a small desktop application: a Slint UI over a Rust backend
that captures a microphone, transcribes locally, optionally normalises the text
with a local model, and pastes the result into whatever app has focus. No
component in this document talks to the network unless section 5 says so.

## 1. Component map

```
┌────────────────────────────────────────────────────────────────┐
│ munrel-dictate (binary)                                        │
│                                                                │
│  ┌──────────────────────┐        ┌───────────────────────────┐ │
│  │ Slint UI             │        │ Rust backend              │ │
│  │ ui/                  │◀──────▶│ src/backend/*.rs          │ │
│  │ pages, history,      │  glue  │ state machine, delivery,  │ │
│  │ settings, About      │        │ history, account, models  │ │
│  └──────────────────────┘        └──────────┬────────────────┘ │
└─────────────────────────────────────────────┼──────────────────┘
                                              │
   ┌──────────────────────────────────────────┼───────────────────────────────┐
   │ vendored engine crates (vendor/)         │                               │
   │                                          ▼                               │
   │  munrel-live          capture (cpal) + STT (transcribe.cpp / GGUF via transcribe-cpp)│
   │  munrel-shortcuts     global hotkey (rdev hook, chord grammar)          │
   │  munrel-scribe-runtime local llama-server supervision + Scribe control   │
   │  munrel-model-install catalogue metadata, download, SHA-256 verification │
   │  munrel-paths         platform data directories                          │
   └──────────────────────────────────────────────────────────────────────────┘
```

| Layer | Lives in | Responsibility | Never does |
|---|---|---|---|
| UI | `ui/` (Slint; theme, atoms and fonts from `munrel-first-run`) | Render state, history, settings, About | Own business logic, touch the filesystem |
| Backend glue | `src/backend/` | Translate Slint callbacks into crate calls, hold the app state machine | Re-implement capture, STT or download logic |
| Capture | `vendor/munrel-live` (`capture/`) | Enumerate devices, record 16 kHz mono, frame the audio | Write a transcript |
| Speech-to-text | `vendor/munrel-live` (STT) + `transcribe-cpp` | Run the Whisper-family model, emit segments | Rewrite the text |
| Enhancement | `vendor/munrel-scribe-runtime` | Supervise a local `llama-server`, build the Scribe control line, stream the cleaned text | Reach a remote model |
| Hotkey | `vendor/munrel-shortcuts` | Register the global shortcut, turn edges into start/stop actions | Read any content |
| Paste | `vendor/munrel-live` (`delivery`) | Put the text on the clipboard, paste it with a synthetic keystroke | Read the focused app's content |
| Model install | `vendor/munrel-model-install` | Fetch catalogue metadata, download, verify checksum, install | Install an unverified file |

The binary is `munrel-dictate`; the Cargo package is `munrel-dictate-app` (lib
`munrel_dictate_app`). The app is one process: the UI thread owns the Slint
event loop, capture and inference run on worker threads, and `llama-server` (if
used) is a child process we start and stop.

## 2. One dictation, end to end

1. **Hotkey.** `munrel-shortcuts` receives the global shortcut. The backend
   moves to `Starting`, then `Listening`. The window is hidden when it was in
   front (so the paste target gets the focus back); there is no floating
   overlay.
2. **Capture.** `munrel-live` records 16 kHz mono PCM from the selected device.
   A second press (or the UI button) ends the capture.
3. **Transcription.** The PCM goes to the local STT engine with the
   selected model. Result: raw text plus segment timings. A recovery WAV is
   written while the take runs, then deleted as soon as transcription and the
   capture both release it (it is kept only if finalisation failed, for crash
   recovery).
4. **Normalisation.** When « Nettoyage Scribe » is on, the raw text and the
   fixed Scribe control line go to the local `llama-server` in one bounded
   call. On any
   failure (missing
   runtime, timeout, rejected answer) the raw transcript is used — dictation
   never fails because cleanup failed.
5. **Delivery.** The cleaned text is put on the clipboard and, when enabled,
   pasted with a synthetic paste keystroke into the app in front. The previous
   clipboard content is not restored (that would race the target app's own
   paste). The take was saved just before: one entry in `history.db` with its
   audio (FLAC), the recognised text and the cleaned version; the target app
   and the latency from the end of the take to the paste are added once the
   paste is done.
6. **Idle.** The speech model stays warm for 30 minutes of inactivity and is
   then unloaded. `llama-server` stays warm until Scribe is turned off or the
   app quits.

Failure paths are explicit states, not silent fallbacks: no microphone
permission (the phase says « Microphone indisponible »), no model (a startup
note points at the Modèles page), cleanup unavailable (raw text, with a one-line
notice), paste blocked or Accessibility not granted (the text stays on the
clipboard and the result card says so).

## 3. Scribe control

Scribe is a text normaliser, not an assistant. Its input is a control line, then
the transcript:

```
[Styling: semi-formal] [Structure: prose] [Context: general] [Lang: fr]
alors euh bonjour
```

The line comes from `munrel_scribe_runtime::ScribeControl`, which has exactly
three axes — `Styling` (`casual`, `semi-casual`, `semi-formal`, `formal`),
`Structure` (`prose`, `lists`) and `Context` (`general`, `email`) — plus the
language. Munrel Dictate has no presets: « Nettoyage Scribe » is on or off,
and when it is on every dictation is sent with the same point of that space,
`munrel_scribe_runtime::DICTATION_CONTROL`:

| Styling | Structure | Context |
|---|---|---|
| `semi-formal` | `lists` | `general` |

`semi-formal` removes fillers and false starts, applies self-corrections and
writes numbers in digits; `lists` turns a spoken enumeration into a bulleted
list and leaves prose as prose; `general` does not force an e-mail layout. The
model follows this closed line only (no free instruction, no translation), so
there is nothing else to choose. Takes under 25 words are not sent at all.
The `[Terms: …]` line (names, products, acronyms the speaker is likely to
dictate) is optional and only added when the terms are available locally; it is
capped at `MAX_TERMS = 20` and its tail is dropped, never its head.

The guard (`munrel_scribe_runtime::verify_for_language`) compares the output
with the input and returns the recognised text when content was lost, invented
or negated; `munrel-scribe-runtime` keeps six fixed dictations and the model's
answers as regression cases of this exact line.

## 4. Data layout

Everything lives under one directory per user. Deleting it resets the app.

```
~/.munrel-dictate/
├── settings.json        # shortcut, Scribe cleanup, language, delivery, telemetry (off by default)
├── catalog-cache.json   # last catalogue listing, so the model page works offline
└── work/                # downloads and installation staging

~/.munrel/users/<account id>/capture/   # the account's Munrel history (`local` without an account)
├── history.db           # one entry per dictation: texts, versions, delivery
├── word_replacements.json  # the dictionary (« Mots et remplacements »), applied to every take
└── recordings/<id>/     # the audio of each dictation (FLAC)

~/.munrel/_system/models/            # shared with the rest of Munrel
├── stt/<model-file>                 # speech models from the catalogue
└── post-processing/<lang>/<file>    # Scribe language models
```

- Without an account, the history lives in the `local` profile. The profile is
  chosen once per run (`backend::history::start`): signing in takes effect at
  the next launch, which moves the local history, dictionary and presets into
  the account (`munrel_history::merge`); signing out starts the app again on
  the local profile.
- Signed in, the history is the account's Munrel history (`munrel-history`):
  the other Munrel apps of the same account on this machine read the same
  `history.db`, so a dictation made here appears in their history too. It
  stays on this machine. Deleting an entry removes its row and its audio.
  The `history.jsonl` of earlier versions is imported once, then renamed
  `history.jsonl.imported`.
- Models are shared with Munrel's other apps so a user who already has one does
  not download it twice. The installer writes into `_system/models` only after
  the SHA-256 matches the catalogue metadata.
- No speech model ships with the app. The onboarding's model step lists the
  catalogue's speech models (public, no account) and installs the chosen
  one; `assets/models/default-model.json` names the recommended row (Parakeet
  v3) and its CC BY 4.0 attribution. Only the Silero VAD
  (`assets/models/vad-model.json`, pinned) is bundled.

## 5. Offline by default

This is an invariant, not a preference. Every network call in the process goes
through `src/backend/` (`cloud`, `updates`, `install_count`, `telemetry`) and must follow an
action of the user, except the ones listed here as automatic:

| Call | Trigger | Endpoint |
|---|---|---|
| Sign up / sign in | user presses the button | Munrel gateway |
| Session check / account summary | launch, deep-link return (`munrel-dictate://`), or debounced window focus return while signed in | Munrel gateway |
| Optional AI preset / Speak-to-Edit | user explicitly selects an AI preset or enables Speak-to-Edit (off by default); **text only, never audio** | user-selected AI provider (local HTTP, personal API key, Z.ai, ChatGPT OAuth PKCE, or Munrel Account AI) |
| Catalogue refresh | at launch then every 3 h, or user presses *Actualiser le catalogue*; no token sent | Munrel gateway |
| Install count | once a day at most, once the setup that announces it is finished, unless the user turned it off; never from a development build | Munrel gateway |
| Model download | user presses *Download* | model host, checksum verified |
| Update check | user presses *Vérifier les mises à jour*, or automatically 30 s after launch then every 3 h, unless the user turned that off | `latest.json` of the newest GitHub release; the archive in the background after an automatic check, else once the user confirms; signature verified, applied at restart (macOS: also at quit) |
| Telemetry | user enables the switch | `https://eu.i.posthog.com` |

Rules enforced in review and in tests:

- No request from a `Drop`, a timer, a startup path or a retry loop — except
  the account's session check at launch, the catalogue refresh, and the
  automatic update check and install count, which the user can turn off.
- No request before a window is shown, except the bundle model load (local).
- The telemetry client is not constructed while the switch is off.
- A build with `--no-default-features` must compile and dictate: offline is not
  a runtime flag over a networked core.

`docs/PRIVACY.md` is the user-facing statement of the same rules. If a change
breaks this table, it is a privacy change and needs the doc updated in the same
commit.

## 6. Platform notes

- **macOS**: hardened runtime, no sandbox (needed for the global hotkey and
  synthetic paste). Entitlements are in `packaging/macos/dictate.entitlements`.
  `LSUIElement` is `false`: the app has a normal window and a Dock icon; the
  menu-bar item is additional.
- **Windows**: NSIS per-user install under `%LOCALAPPDATA%`, no administrator
  elevation, uninstaller removes the program but keeps user data unless the
  user ticks "also delete my history".
- **Both**: the model runs in-process; `llama-server` is an optional child
  process, and its absence degrades to raw transcripts rather than breaking
  dictation.
