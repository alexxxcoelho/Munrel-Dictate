# Contributing to Munrel Dictate

Thanks for looking. This is a small, deliberately narrow application: local
dictation and light text cleanup. Please read the scope before opening a large
pull request — a feature that does not fit will be declined even if it is well
built.

## Before you start

- **Bugs and small fixes**: open the PR directly.
- **New features**: open an issue first. Say what problem it solves and how it
  stays offline-first.
- **Security issues**: do **not** open a public issue. See `SECURITY.md`.

## Development setup

You need a Rust toolchain (stable) and CMake; on macOS the Xcode command line
tools, on Windows Visual Studio's C++ build tools and the Vulkan SDK (see the
README).

```sh
git clone https://github.com/alexxxcoelho/Munrel-Dictate.git
cd Munrel-Dictate
cargo run                 # debug build; the onboarding installs a speech model
```

There is no `.env` to fill: the app reads its configuration on first launch and
stores it under `~/.munrel-dictate/` (see `docs/ARCHITECTURE.md`).

The default speech model is not in the repository (it is a binary).
Fetch it once:

```sh
./scripts/fetch-default-model.sh
```

The script verifies the size and the SHA-256 pinned in
`assets/models/default-model.json` and refuses to install anything that does not
match.

**No build step requires a secret.** Signing keys, notarisation credentials and
API tokens live in CI secrets only. A pull request that needs one to build or to
pass tests will be sent back.

## Every source file starts with the SPDX header

This is not optional and a lint job enforces it. The Project is dual-licensed,
so each file must say so:

| File type | Header |
|---|---|
| `.rs`, `.slint`, `.sh`, `.yml` | `// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial` |
| `.toml`, `.sql`, `.rb`, `.ps1` (`#`) | `# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial` |
| `.json` | **no comment is possible — do not add one** |

Put it on the first line, above any shebang only where the interpreter allows
it (for shell, the shebang stays first and the header goes on line 2).

## Licence of your contribution

Every contribution must be covered by the CLA: `CLA.md`. The CLA Assistant bot
prompts you on your first pull request; post the sentence it asks for and you
are done for all future contributions.

The CLA is what makes the dual licence possible: it lets the Project ship your
work under the AGPL **and** under the commercial licence. A contribution that
cannot be relicensed cannot be merged.

## Commit and pull-request expectations

- One logical change per PR. Refactors separate from behaviour changes.
- Commit messages: a short imperative subject line, then *why* in the body.
  No emoji, no "fix stuff".
- Run `cargo fmt` and `cargo clippy` locally before pushing; CI runs both.
- Add or update a test when you change behaviour. Bug fixes get a regression
  test.
- Update the docs you invalidate. If you change the Scribe control line, update
  `docs/ARCHITECTURE.md`; if you change a data path, update the privacy doc.
- Do not reformat files you did not otherwise touch. It makes review
  impossible.

## Never include

- **Gateway code or credentials.** This repository is the desktop app only.
- **Customer data**: transcripts, audio, account identifiers, screenshots of
  someone's screen. Use synthetic samples.
- **Secrets of any kind**: API keys, tokens, certificates, keystores, `.env`
  files, private URLs. CI runs a secret scan and a hit blocks the merge.
- **Model binaries.** They are downloaded and verified, never committed.
- **Anything copyleft-incompatible** without discussion: code under a licence
  that cannot be combined with `AGPL-3.0-only`.

## Review

A maintainer reviews every PR. Expect questions about scope and licensing.
Changes to `LICENSE`, `COMMERCIAL.md`, `CLA.md`, `LICENSE-MODELS.md` and the
packaging scripts need an explicit maintainer approval — a drive-by edit there
will be closed.

## Reporting a security issue

See `SECURITY.md`. Do not use the public issue tracker.
