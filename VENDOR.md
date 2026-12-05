# Vendored engine crates

Munrel Dictate is built from the shared Munrel engine. This repository is
generated from the monorepo commit below; `vendor/` contains exactly the crates
its manifests resolve to, at that commit.

- monorepo commit: `92d6b906d`
- generated: 2026-12-05T14:43:57Z
- engine crates: 22
- patched third-party crates: `rdev`, `transcribe-cpp-sys`, `i-slint-compiler`, `i-slint-core`
  (their own licences apply; `vendor/patches/README.md` says why)

The vendored crates are Munrel code published under
`AGPL-3.0-only OR LicenseRef-Munrel-Commercial`, like the product. They are
vendored rather than fetched so the public tree builds without access to the
monorepo. Do not edit them here: change them upstream and re-run the sync.
