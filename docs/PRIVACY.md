# Privacy

Munrel Dictate runs on macOS and Windows. The paths and system services below
are the macOS ones; on Windows, the same folders sit in your user folder
(`%USERPROFILE%`) and the session tokens in the Windows Credential Manager.

**Munrel Dictate is offline by default.** Everything it does with your voice
happens on your machine. This document says exactly what is stored, what can
leave the device, and what never does.

Last updated: 2026-12. If this file and the application disagree, the more
conservative statement wins and the file is a bug — please report it.

## 1. What never leaves your device

- **Audio.** Your microphone stream is written to memory while you dictate,
  then kept with the dictation in your history (a FLAC file per dictation) so
  you can listen to it again. It is never uploaded. Deleting a dictation
  deletes its audio.
- **Transcripts and cleaned-up text.** They are produced locally and pasted
  locally.
- **Dictation history.** Stored locally in `~/.munrel/users/local/capture/`
  (`history.db` and `recordings/`) while you use the app without an account,
  and in `~/.munrel/users/<account id>/capture/` once you are signed in. The
  other Munrel apps of the same account on this machine read the latter too.
  After you sign in, the next launch moves the local history, dictionary and
  presets into the account's folder, on this machine only. Each entry keeps the recognised text,
  the cleaned text, the app it was pasted into and how long the paste took.
  Your dictionary of word replacements (`word_replacements.json`) sits beside
  it and is shared the same way.
- **Model files.** Downloaded once, stored locally, run locally. Catalogue
  models live under `~/.munrel/_system/models` (shared with the rest of Munrel,
  so an existing model is not downloaded twice). No speech model ships with
  the application: the first one is installed during the onboarding.
- **Settings.** `~/.munrel-dictate/settings.json`.
- **Your account session**, if you signed in: its tokens in the macOS Keychain (if the secret store is unavailable, an owner-only file,
  mode `0600`, and the app says so), removed when you sign out.
- **Which catalogue models you browsed**: `catalog-cache.json`, a local cache.

There is **no transcript sync, no cloud history, no remote backup, and no
account-side copy of anything you dictate.** Deleting the folders above
deletes everything Munrel Dictate knows about you.

## 2. What can leave the device

The app makes three kinds of request on its own: it reads the public model
catalogue (2.2), looks for updates (2.3, can be turned off) and reports the
anonymous install count (2.5, can be turned off). If you are signed in, it also
checks the session at launch and refreshes the account summary when you return
to the window. Everything else follows an explicit action or choice of yours:
signing in, a download, a preset or AI connection you selected, or a switch you
turned on.

### 2.0 Optional AI presets and Speak-to-Edit (off by default)

The default preset is **Nettoyage local (Scribe)**: 100% local and offline. If
you explicitly switch to a formatting preset (`E-mail`, `Message`, `Résumé`,
`Traduction`, or a custom preset) or enable Speak-to-Edit with an online AI
connection:

- **Only transcript text** (and selected text when using Speak-to-Edit) is sent
  to the single provider you chose (personal API key, Z.ai, ChatGPT OAuth PKCE,
  or Munrel Account AI). **Voice audio is never uploaded.**
- With a local HTTP endpoint (Ollama, LM Studio, llama-server), text stays on
  loopback (`127.0.0.1` / `localhost` / `[::1]`).
- If the provider fails (offline, timeout, 401/402, empty Wallet, limit
  reached), the app keeps the locally cleaned Scribe text and never silently
  switches from your own AI connection to a paid Munrel balance.
- API keys and OAuth tokens are stored in the OS secret store (macOS Keychain /
  Windows Credential Manager, or the owner-only `0600` fallback file).

### 2.1 Account creation or login

**No account is needed** to install a model, dictate, clean up text locally or
use your own AI connection. A free Munrel account is only needed for Munrel's
managed AI, and the app asks for it when you choose that AI. If you create one
or sign in, the app contacts Munrel's gateway over HTTPS and stores the
resulting session tokens locally. While you are signed in, it checks the
session once at each launch (and renews it when it expires); signing out
revokes it on the server. Data sent: your email address and the
credentials you enter (or the provider's sign-in, if you use Google, Apple or
GitHub). Your audio and your text are never sent; dictation itself never needs
the network.

### 2.2 Catalogue model download

The catalogue is public. The app reads it from Munrel's gateway at launch, then
every three hours while it runs, without any account or identifier, even if you
are signed in. When you install a model, the file is fetched from the model
host (Hugging Face). Data sent: what any download sends (your IP address) and
the app's version in the user agent. No audio, no text, no history. The file's SHA-256 is verified before
use; a mismatch aborts the install.

### 2.3 Checking for updates

The app looks for a new version shortly after launch, then every three hours
while it runs, and whenever you ask (*Vérifier les mises à jour* in Settings).
The automatic check is **on by default**; you can turn it off in Settings ›
About. Versions up to 0.4.2 only checked when asked. A check downloads one small public
file, `latest.json`, from the newest release on GitHub
(`https://github.com/alexxxcoelho/Munrel-Dictate/releases`). Data sent: what any
download sends (your IP address, to GitHub) and the app's version in the user
agent. No account, no identifier, no audio, no text.

An update found by the automatic check is downloaded in the background, from
the same GitHub release; with the automatic check off, it is downloaded only
after you confirm it. It is installed when you restart the app from its update
button (on macOS, also when you quit the app), and only if its
signature matches the key built into the app; an unsigned or wrongly signed
file is discarded before it touches the disk.

### 2.4 Opt-in telemetry

Telemetry is **disabled by default**. It is enabled only by a switch in
Settings that is off until you turn it on, and it can be turned off again at any
time; turning it off stops all sending immediately **and erases the install
identifier** from your settings. The SDK is **not initialised** while the switch
is off — no third-party analytics code runs, no identifier is generated, no
request is made.

When enabled, events go to **PostHog EU** (`https://eu.i.posthog.com`). Data
residency is the EU region.

### 2.5 Anonymous install count

To know how many people use the app, it reports to Munrel's gateway that this
installation is in use, **at most once a day**. This is the whole request:

```json
{
  "install_id": "<random UUID, made for this count only>",
  "app_version": "0.5.0",
  "os": "macos",
  "arch": "aarch64"
}
```

- The last step of the setup announces it, with its switch. Nothing is sent
  before you finish the setup. The switch is **on** for a new installation. If
  you installed the app before this count existed, it stays **off** unless you
  turn it on.
- The identifier is random. It is not derived from your hardware, and it is
  linked neither to your account nor to the telemetry identifier of 2.4.
- The server keeps the identifier, the version, the system, the processor
  family, the first and last day seen and the days of use, for 13 months at
  most. It does not store your IP address with them.
- Turn it off in Settings › Account › Privacy (Settings on a phone): the
  identifier is erased from your settings, and the server is asked once to
  delete everything stored under it. If you are offline at that moment, the
  record is deleted when it expires.
- Development builds, and builds that use another gateway, send nothing.

## 3. Telemetry: exactly what is sent

This section is about the opt-in telemetry of 2.4. The app sends only the
events below, and only while its switch is on:

| Event | When | Its own properties |
|---|---|---|
| `capture_dictation_completed` | a dictation finished | `scribe_cleanup`, `language`, `model_family`, `duration_bucket`, `success` |
| `dictate_upsell_clicked` | you clicked *Passer à Munrel* / *Découvrir* | `surface` (`popover` or `dashboard`) |
| `dictate_upsell_dismissed` | you closed the *Passer à Munrel* card | none |
| `dictate_update_installed` | first launch after an update | `from_version` |
| `dictate_tip_viewed` | a feature tip came on screen | `step` |
| `dictate_tips_skipped` | you skipped a batch of feature tips | `steps` |
| `dictate_onboarding_download_started` | you pressed the setup's download button | `speech_models`, `cleanup_languages` (counts) |
| `dictate_ai_preset_selected` | you switched the active preset | `preset_kind`, `source` |
| `dictate_ai_transform_completed` | an optional AI preset or Speak-to-Edit finished | `preset_kind`, `source`, `used_fallback`, `speak_to_edit` |

Every event also carries `$lib`, `app`, `app_version` and `os`. The complete
payload of the dictation event is:

```json
{
  "api_key": "<build-time PostHog project key>",
  "event": "capture_dictation_completed",
  "distinct_id": "<random install id, generated when you opt in>",
  "timestamp": "<RFC 3339>",
  "properties": {
    "$lib": "munrel-dictate",
    "app": "dictate",
    "app_version": "0.2.0",
    "os": "macos",
    "scribe_cleanup": true,
    "language": "fr",
    "model_family": "Whisper",
    "duration_bucket": "0-5s | 5-30s | 30s-2m | 2m+",
    "success": true
  }
}
```

That is the whole schema. There is no other event, no screen view, no person
profile, no session recording, no autocapture. The install id is not linked to
your account: it is created locally when you enable the switch, is a random
UUID, and is erased when you turn the switch off. If no PostHog key was
compiled into the build you are running, the switch is disabled and the app can
send nothing at all.

The following are **never** collected, at any setting:

- audio, raw or compressed, or any part of it;
- transcripts, cleaned text, clipboard content, or text you dictated;
- keystrokes, or the contents of the window you dictated into;
- file paths, window titles, application names you used;
- contacts, calendar, email, or any other account data;
- precise location, IP-derived or otherwise. No geolocation lookup is performed.

**Identity.** Telemetry is keyed to a random install identifier generated on
your machine when you enable the switch, plus the events above. It is not
tied to your Munrel account. Turning the switch off
erases it (as does deleting `~/.munrel-dictate/`); a later opt-in creates a new,
unrelated one.

**Retention.** At PostHog EU, events are retained for **12 months** and then
deleted by the retention policy. Aggregated, non-personal counters (for example
"how many launches this version had this week") may be kept longer.

## 4. What Munrel's own servers see

Without an account, Munrel's servers see the public catalogue requests (2.2)
and the anonymous install count (2.5). Your voice never reaches them. Text
reaches them only if you choose Munrel's managed AI (2.0).

If you have an account: your email, a hashed password, the account's
creation date and whether you separately consented to product news, for as long as the account exists. Deleting
your account (email us) removes that record within 30 days, except for records
we must keep for accounting or legal reasons.

## 5. Local security

- The data folder is created with your user's permissions only
  (`0700`). Other local users cannot read it.
- Session tokens are stored in the macOS Keychain (or, if it is unavailable,
  in an owner-only file, mode `0600`), and are removed when you sign out.
- **Accessibility permission (macOS)** is requested for exactly two operations:
  registering the global shortcut and sending the paste keystroke to the app you
  are dictating into. The app does not read the contents of other windows and
  does not log them. Revoke it in System Settings → Privacy & Security →
  Accessibility and dictation still works, but the global shortcut stops firing
  when another app has focus.
- Temporary audio is deleted when a dictation finishes. A take interrupted by a
  crash can leave one recovery WAV in the system temporary folder; it is never
  uploaded and can be deleted with the rest of the folder.

## 6. Your rights

Under the GDPR (EU/EEA) and the nLPD (Switzerland), you have the right to
access, rectify, erase, restrict, port and object to the processing of your
personal data, and to withdraw consent at any time.

- **Telemetry consent**: withdraw in Settings, or by email. Withdrawal is
  immediate and does not require a reason.
- **Account data**: ask for deletion by email.
- **Install count**: turn it off in Settings (2.5).
- **Local data**: delete `~/.munrel-dictate/` and the `local` folder and your
  account's folder under `~/.munrel/users/`. On our side, only what section 4
  lists remains.
- **Complaint**: you may lodge a complaint with your supervisory authority (in
  Switzerland, the FDPIC; in the EU, your national DPA).

We answer requests within 30 days at hello@munrel.com.

## 7. Children

The app is not directed at children under 16 and we do not knowingly collect
data from them.

## 8. Changes

A change to this policy that widens what leaves the device is a breaking change:
it ships with a version bump that says so in the release notes, and any new
telemetry category starts switched off. The history of this file is in the
public repository (`docs/PRIVACY.md`) — you can read every past version.

## 9. Contact

- Privacy: hello@munrel.com
- Security: `SECURITY.md`
- Everything else: https://munrel.com

Powered by Munrel — https://munrel.com
