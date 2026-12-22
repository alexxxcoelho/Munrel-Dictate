# Changelog — Munrel Dictate

All notable changes to Munrel Dictate are documented in this file.

## 0.4.2 — 2026-12-22

### New

- Munrel Dictate now tells you when a newer version of one of your installed local models is available. You can update everything in one click or choose to do it later.
- Models that have been revised since you installed them are now detected and offer an update action in settings.

### Improved

- Presets linked to an app or website are now suggested reliably when you dictate there. For example, the email preset is offered in your mail app or webmail.
- App and website preset suggestions now work even when AI-based suggestions are turned off, or when the content of the active window can't be read.
- Official presets installed before app and website rules existed now come with sensible defaults, unless you have customized them.

### Fixed

- On macOS, system audio capture now works properly with Bluetooth and USB headsets that have a built-in microphone, instead of recording the microphone by mistake.
- "Mute other apps" no longer silences the sound you are trying to transcribe when system audio is your input source.
- The quick preset picker's dropdown now stays open while you make your choice.

## 0.4.0 — 2026-12-22

### New

- Browse and add ready-made presets from the new preset Marketplace.
- Get preset suggestions based on the app or website you're using. When several presets fit, you can choose between them, and suggestions also cover imported and re-transcribed recordings.
- Fill in a preset's variables in a quick input popup when you run it.
- Use Speak to Edit to change text with your voice.
- Set up AI providers and custom models in the redesigned AI models settings.
- Choose the model that powers smart suggestions in Settings, and switch AI models from the status bar.
- Pick a preset directly from the tray menu.

### Improved

- Presets now appear in both the Apply and Re-transcribe menus, each listed only once, and the view switches to the new version when it's ready.
- Model pickers show clear model names and load the available models automatically.
- The account section in Settings has a clearer summary.

### Fixed

- Account and privacy buttons now open the right web page directly.
- The main window frame is no longer cut short on macOS.

## 0.3.3 — 2026-12-13

### New
- Interactive feature tips across screens to help discover controls and shortcuts.
- Added Arabic, Greek, and Vietnamese to the supported dictation language names.

### Improved
- Updated speech model catalog and built-in model metadata.
- Improved system tray behavior and slider controls.

### Fixed
- Status bar entries now size cleanly to fit their labels.
- Rich text selection styling and bold-italic display fixes.

## 0.3.2 — 2026-12-12

### Fixed
- Sign-in buttons on Windows now open the web browser instead of File Explorer.

## 0.3.1 — 2026-12-10

### Improved
- Improved live audio streaming stability during dictation sessions.

## 0.3.0 — 2026-12-10

### Improved
- Refined rail section typography and visual consistency across windows.

## 0.2.9 — 2026-12-10

### New
- Added Cohere 2.0 speech recognition model support.

### Fixed
- Windows app no longer opens a console window at launch, and the Settings window opens in front reliably.

## 0.2.8 — 2026-12-07

### Improved
- Maintenance and packaging update.

## 0.2.5 — 2026-12-07

### Improved
- Windows release build and packaging improvements.

## 0.2.4 — 2026-12-05

### Improved
- Updated third-party license notices and streamlined Windows NSIS installer packaging.

## 0.2.3 — 2026-12-05

### Fixed
- Rebuilt macOS and Windows app icons cleanly from the high-resolution logo so small 16 px and 32 px icons render sharply.

## 0.2.2 — 2026-12-05

### Improved
- Windows build, Vulkan runtime packaging, and automated test suite fixes.

## 0.2.1 — 2026-12-05

### Improved
- Updated Scribe Nano branding, model licensing notices, and documentation for macOS and Windows.

## 0.2.0 — 2026-12-05

### New
- First public release of Munrel Dictate for macOS (Apple silicon) and Windows.
- Local, offline speech-to-text dictation with floating notch, live waveform, file import, custom dictionary, Scribe cleanup, and weekly dashboard.
- Guided first-run onboarding with language selector, microphone test playback, global shortcut capture (including single right-side modifier keys), and permission setup.
- Signed automatic updates and menu bar / system tray popover.
