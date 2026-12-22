# Vendored engine crates

Munrel Dictate is built from the shared Munrel engine. This repository is
generated from the monorepo commit below; `vendor/` contains exactly the crates
its manifests resolve to, at that commit.

- monorepo commit: `549cc6210`
- generated: 2026-12-22T12:35:22Z
- engine crates: 28
- patched third-party crates: `rdev`, `transcribe-cpp-sys`, `i-slint-compiler`, `i-slint-core`, `i-slint-common`, `accesskit_macos`
  (their own licences apply; `vendor/patches/README.md` says why)

The vendored crates are Munrel code published under
`AGPL-3.0-only OR LicenseRef-Munrel-Commercial`, like the product. They are
vendored rather than fetched so the public tree builds without access to the
monorepo. Do not edit them here: change them upstream and re-run the sync.
