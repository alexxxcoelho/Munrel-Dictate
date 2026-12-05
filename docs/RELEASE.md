# Release checklist

Run this top to bottom. Nothing is "probably fine": each step either passes or
the release stops. CI automates most of it (`.github/workflows/release.yml`);
this file is the human version, and the one to follow if CI is unavailable.

## 0. Before you start

- [ ] You are on a clean checkout of `main`, synchronised with the remote.
- [ ] You have the Apple Developer ID certificate in the login keychain, and the
      Windows certificate as a `.pfx`.
- [ ] You know the version number. The app version, `Cargo.toml`, the tag and
      the DMG file names all use it, with no leading `v` in the file names.

## 1. Version bump

- [ ] `Cargo.toml`: `version = "0.1.x"` (and `Cargo.lock`).
- [ ] `packaging/windows/dictate.nsi`: `!define VERSION` matches exactly.
- [ ] `packaging/macos/Info.plist`: `CFBundleShortVersionString` and
      `CFBundleVersion` — the short string is the marketing version, the build
      number is monotonically increasing.
- [ ] `CHANGELOG.md` (if present) has the version, the date, and a section
      saying **whether anything new leaves the device**. A privacy-relevant
      release must say so at the top.

## 2. Model checksum pin

- [ ] `assets/models/default-model.json` has a 64-hex `sha256` and the exact
      `size_bytes` — **not** `REPLACE_ME_BEFORE_RELEASE`.
- [ ] `./scripts/fetch-default-model.sh --dry-run` prints the expected plan and
      exits 0.
- [ ] `./scripts/fetch-default-model.sh --out-dir /tmp/mc-release-check`
      downloads once and verifies into a temporary directory. Delete it
      afterwards; the binary is never committed (`assets/models/*.bin` and
      `*.gguf` are git-ignored).
- [ ] The file that ends up in the bundle has the same SHA-256 as the pin.
      `scripts/package-macos.sh` re-verifies this before assembling the `.app`
      (and fails if it cannot).

## 3. Licences and third-party notices

- [ ] `./scripts/third-party-licenses.sh` regenerates
      `THIRD_PARTY_LICENSES.txt` with no failed or unknown licence. It fails
      closed on a licence outside `about.toml`'s allowlist.
- [ ] `./scripts/check-license-policy.sh` prints the inventory and exits 0.
      Slint showing `GPL-3.0-only` is **expected** and fine under the AGPL (see
      `THIRD_PARTY_LICENSES.md`); GPL-2.0-only, SSPL, BUSL, Commons Clause or
      `UNLICENSED` is a stop.
- [ ] `THIRD_PARTY_LICENSES.md` still matches the direct dependency list. A new
      direct dependency without a row is a documentation bug.
- [ ] `LICENSE`, `LICENSE-MODELS.md`, `COMMERCIAL.md` and
      `THIRD_PARTY_LICENSES.txt` are staged for the bundle.
- [ ] If this release ships model weights, the model card has no remaining
      placeholders in the sections it publishes.

## 4. Legal documents are current

- [x] `COMMERCIAL.md`, `LICENSE-MODELS.md`, `CLA.md`, `NOTICE`, `SECURITY.md`
      and `docs/PRIVACY.md` are final: approved by the owner on 2026-12-04, DRAFT
      banners removed. A later substantive change needs the same approval
      before it ships.
- [x] Every contact address in those files is hello@munrel.com.
- [x] No *TO CONFIRM* placeholder remains: the CLA is governed by Swiss law,
      with the courts of Geneva as exclusive jurisdiction (no arbitration).

## 5. Build

```sh
# on each target, from the repository root
cargo build --release --locked
```

- [ ] macOS arm64 built (Apple silicon only: no Intel build is shipped).
- [ ] Windows x86_64 built on a Windows runner (cross-compiling the audio and
      keyboard layers is not supported), with the MSVC environment and the
      Vulkan SDK (CI: `.github/actions/windows-build-env`, which also points
      CMake at `packaging/windows/cmake-toolchain.cmake`).
- [ ] `cargo test --release` passes on each platform, or the CI matrix is green.
- [ ] macOS: `target/release/transcribe-libs/*.dylib` and the `libonnxruntime*`
      dylib exist next to the binary. `package-macos.sh` refuses to assemble
      without them and embeds them in `Contents/Frameworks` with the rpath.
- [ ] Windows: the ONNX Runtime DLL sits next to `munrel-dictate.exe` in the
      staging directory (the packaging script copies every `*.dll`).

## 6. macOS: sign, notarise, staple

Environment (CI secrets, never committed):

```
CODESIGN_IDENTITY       Developer ID Application: … (TEAMID)
APPLE_ID                Apple ID used for notarisation
APPLE_TEAM_ID           Team identifier
APPLE_APP_PASSWORD      app-specific password
```

- [ ] `./scripts/package-macos.sh --arch arm64` produces
      `Munrel-Dictate-<version>-arm64.dmg`.
- [ ] `codesign --verify --deep --strict --verbose=2 "Munrel Dictate.app"`
      says "valid on disk" and "satisfies its Designated Requirement".
- [ ] `spctl -a -vvv -t install "Munrel Dictate.app"` says `accepted`,
      `source=Notarized Developer ID`.
- [ ] `xcrun stapler validate "Munrel Dictate.app"` and `… <dmg>` both say the
      ticket is valid.
- [ ] The DMG opens on a machine that has never seen the app, with no
      right-click trick and no Gatekeeper warning.
- [ ] `Contents/Resources/models/<default model file>` is inside, with the
      pinned checksum (the file name comes from
      `assets/models/default-model.json`; the packaging script resolves it and
      fails if the model is missing).
- [ ] `Contents/Resources/{LICENSE,LICENSE-MODELS.md,COMMERCIAL.md,THIRD_PARTY_LICENSES.txt}`
      are inside.
- [ ] `plutil -lint packaging/macos/Info.plist` passes; the built
      `Info.plist` has `LSUIElement=false`, `CFBundleIdentifier=ch.munrel.dictate`,
      `LSMinimumSystemVersion=12.0`, a non-empty `NSMicrophoneUsageDescription`.
- [ ] Launch the built app, dictate once, check About shows **Powered by
      Munrel**.

## 7. Windows: sign, package

Environment (CI secrets): `WINDOWS_CERT_PFX_BASE64`, `WINDOWS_CERT_PASSWORD`,
optionally `WINDOWS_TIMESTAMP_URL`.

- [ ] `pwsh -File scripts/package-windows.ps1 -Version <version>` stages
      `models\`, `scribe-runtime\` (only if present), `licenses\`, then runs
      `makensis packaging/windows/dictate.nsi`.
- [ ] `Munrel-Dictate-<version>-setup.exe` exists and is signed
      (`signtool verify /pa /v`), with a timestamp.
- [ ] Install on a clean Windows 11 VM: per-user, no UAC prompt, Start Menu
      shortcut works, uninstall removes the program and leaves history unless
      the user asked otherwise.
- [ ] Dictate once, check About shows **Powered by Munrel**.
- [ ] Unsigned fallback: if the certificate secrets are absent, the script warns
      and produces an unsigned installer. The release workflow then **leaves
      Windows out** (no `setup.exe`, no `windows-x86_64` entry in
      `latest.json`) and publishes the macOS release alone: Windows is optional
      until there is a certificate. A macOS build without the Apple secrets, on
      the other hand, makes the release a **draft**: never publish that draft.

## 7b. Build-time keys and the update channel

Two public values are compiled into the app, and one private key signs the
updates. None of them is in the source tree.

| Name | Kind | Where it lives | Without it |
|---|---|---|---|
| `MUNREL_DICTATE_POSTHOG_KEY` | PostHog **project** key (public, `phc_…`) | repository secret or variable | the telemetry switch is disabled: the build can send nothing |
| `MUNREL_DICTATE_UPDATE_PUBKEY` | minisign **public** key, base64 of the whole `.pub` file | repository secret or variable | no self-update in that build (Settings says so) |
| `MUNREL_DICTATE_UPDATE_SIGNING_KEY` | minisign **secret** key, the whole `.key` file | repository **secret** only, and an offline backup | no `latest.json`: installed apps do not see the release |

The two public values are read by `option_env!` when `cargo build --release`
runs (`src/core/analytics.rs`, `src/core/updates.rs`); the workflow passes them
to the Build step. A local or forked build without them simply has neither
feature.

### Creating the update key pair (once)

On a trusted machine, with [minisign](https://jedisct1.github.io/minisign/):

```sh
minisign -G -W -p dictate-update.pub -s dictate-update.key
base64 < dictate-update.pub | tr -d '\n'   # → MUNREL_DICTATE_UPDATE_PUBKEY
cat dictate-update.key                      # → MUNREL_DICTATE_UPDATE_SIGNING_KEY
```

`-W` writes the secret key without a password, because CI cannot type one; it
is protected by living only in the repository secret and in an offline backup
(password manager). Delete the local copy afterwards. **Never regenerate it**:
a new key pair means every installed copy refuses the next update, and users
must reinstall by hand. Rotate only by shipping a release whose built-in key is
the new one, signed with the old one.

### What the release produces for self-update

- `Munrel-Dictate-<version>-<arch>.app.tar.gz` — the signed, notarised `.app`
  the DMG was made from (macOS replaces the bundle in place);
- the Windows installer itself (run with `/S /R`: silent, then the app starts
  again);
- `latest.json` — `{version, pub_date, notes, platforms: {darwin-aarch64,
  windows-x86_64: {url, signature}}}`, each signature being the
  base64 of the minisign `.sig` of that file.

The app reads
`https://github.com/alexxxcoelho/Munrel-Dictate/releases/latest/download/latest.json`,
so a release marked *pre-release* is never offered. Check after publishing:

- [ ] `latest.json` is attached to the release and names the new version.
- [ ] An installed previous version, *Vérifier les mises à jour*, finds it,
      installs it after confirmation and restarts on the new version.

## 8. Secrets and privacy scan on the public tree

- [ ] `gitleaks detect --no-git --source .` is clean over the tree you are about
      to tag.
- [ ] Grep for the placeholders that must not ship:
      `REPLACE_ME_BEFORE_RELEASE`, `TO CONFIRM`, `sk-`, `ghp_`,
      `BEGIN .*PRIVATE KEY`.
- [ ] No `.env`, no `.pfx`, no `.p12`, no keychain export, no `target/`.
- [ ] `git status` shows only intended files; `git diff` has no debug print of a
      token, URL with credentials, or user path.
- [ ] `docs/PRIVACY.md` matches what the app actually does in this version,
      including the telemetry default (**off**).

## 9. Publish

- [ ] Run `scripts/release-public.sh` (or the maintainer's release menu that
      calls it). It commits the export to `main` and starts `release.yml`
      there (`workflow_dispatch`); the workflow creates the `v<version>` tag
      with the release, at the commit built. Choose:
      - `--platforms both|macos|windows`: what the release must carry;
      - `--runner github`: the workflow builds them. One job per stage
        (build, notices, package, publish): a failed stage is fixed and
        rerun alone (« Re-run failed jobs »);
      - `--runner local`: this machine builds its own platform with
        `scripts/release-build.sh` / `.ps1` (the scripts the workflow runs),
        uploads it to the draft release, and the workflow only publishes
        (`latest.json` is signed there: the key stays on GitHub). For both
        platforms, run the same command on the Mac and on the PC; the
        release stays a draft until the second one has uploaded.
- [ ] A failed or draft release is rerun under the **same** version. A
      published one is only changed with `--update`: the platforms built
      replace their files in it, the others stay, `latest.json` is
      re-signed. Installed apps of that version are not offered the
      rebuild: to reach them, release a new version.
- [ ] The release is published, not a draft. A draft means a platform is
      still missing (the run says which), or macOS was built without its
      signing secrets.
- [ ] The GitHub Release carries, per platform it ships, plus `latest.json`
      (§7b) and `SHA256SUMS`: `Munrel-Dictate-<version>-arm64.dmg` and
      `Munrel-Dictate-<version>-arm64.app.tar.gz` (macOS),
      `Munrel-Dictate-<version>-setup.exe` (Windows). A version for one
      platform only has a `latest.json` for that platform: the others' apps
      see no update (not an error).
- [ ] `SHA256SUMS` verifies against the downloaded files:
      `shasum -a 256 -c SHA256SUMS`.
- [ ] Release notes: what changed, what broke, and anything privacy-relevant.
      No superlatives, no invented numbers.
- [ ] Website download links point at the new tag, not at `releases/latest` with
      a stale filename.

## 10. After the release

- [ ] Close the release milestone; move unfinished issues to the next one.
- [ ] If a dependency changed under you during the release, regenerate the
      notices and say so in a follow-up release note.
- [ ] Archive the notarisation logs (`notarytool log <id>`) with the release
      records — they are the evidence if Apple ever disputes a build.
- [ ] Revoke any temporary keychain created by CI. The workflow does this in a
      `trap`/`finally`; check the job log.

## Rollback

If a release is broken:

1. Do **not** delete the tag or the release: users may already have downloaded
   it. Mark the release "pre-release" and edit its notes to point at the
   previous version.
2. If the download itself is compromised, remove its assets from the release
   (keep the tag and the notes).
3. Publish `v<next patch>` with the fix: installed apps only move to a new
   version. Replacing a platform's files in a published release (`--update`)
   is for a build that never reached users correctly (a broken installer,
   say), not a rollback.
