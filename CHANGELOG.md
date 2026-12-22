# Changelog — Munrel Dictate

All notable changes to Munrel Dictate are documented in this file.

## Unreleased

### New

- No account needed anymore: install a model and start dictating right away. You are only asked to sign in when you choose Munrel's managed AI. Your own API keys, ChatGPT and local models work without an account.
- Smart preset suggestions need an account too. Presets linked to an app or website are still suggested without one.
- Without an account, your history, dictionary and presets stay on this computer. If you sign in later, they join your account the next time the app starts.
- Munrel Dictate can count installations anonymously: a random identifier, the version and the system, once a day. The last setup step shows it, and you can turn it off there or in Settings › Account. It stays off if you already used the app.
- Munrel Dictate now downloads new versions in the background. When one is ready, click "Restart to update" in the menu bar panel, the main window or Settings › About. You can turn this off in Settings › About.

## 0.4.3 — 2026-12-22

### New

- No account needed anymore: install a model and start dictating right away. You only need to sign in for managed AI features, such as smart preset suggestions. Your own API keys, ChatGPT and local models work without an account.
- Without an account, your history, dictionary and presets stay on this computer. If you sign in later, they join your account the next time the app starts.
- New versions now download in the background. When one is ready, click "Restart to update" in the menu bar panel, the main window or Settings › About. You can turn this off in Settings › About.
- Munrel Dictate can now count installations anonymously, sending only a random identifier, the app version and your system once a day. The last setup step tells you about it, and you can turn it off there or in Settings › Account. It stays off if you already used the app.

## 0.4.2 — 2026-12-22

### New

- Munrel Dictate now tells you when a newer version of an installed model is available and lets you update it.
- Presets linked to an app or website are now suggested whenever you dictate there, even with smart suggestions turned off.

### Improved

- System audio capture on macOS now uses the native system audio capture built into macOS. macOS may ask for your permission the first time you use it.
- The app you are dictating into is now recognized more reliably, so app-specific presets are suggested even when the window's content can't be read.

### Fixed

- Fixed system audio recording on macOS picking up the microphone instead when using a headset or other output device with a built-in mic.
- Recording system audio no longer mutes the sound you are trying to capture when "mute other apps" is enabled.
- The dropdown in the quick preset prompt now stays open while you make your choice.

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
