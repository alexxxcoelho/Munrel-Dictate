#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Munrel Dictate macOS release build, in stages. The release workflow runs
# each stage in its own job; a maintainer's Mac runs them all in a row
# (scripts/release-public.sh --runner local). Same script, same steps: what
# passes on one passes on the other.
#
#   build     bundled VAD and Scribe runtime (pinned, verified), then the app
#             and its update helper (cargo build --release)
#   notices   THIRD_PARTY_LICENSES.txt (cargo-about)
#   package   signed and notarised .app and DMG, then the update archive
#   all       the three, in that order (default)
#
# Usage:
#   ./scripts/release-build.sh --version 0.2.4
#   ./scripts/release-build.sh --version 0.2.4 --stage build --handoff dist/macos-build.tar
#   ./scripts/release-build.sh --version 0.2.4 --stage package --handoff dist/macos-build.tar
#
#   --arch arm64|x64   default arm64 (the only one shipped)
#   --handoff FILE     build: also pack what package needs into FILE;
#                      package: unpack FILE first (the jobs run on different
#                      machines, and an artifact upload drops the exec bits)
#   --unsigned         package without signing (a fork without the secrets);
#                      such a DMG is never published
#
# Output: dist/Munrel-Dictate-<version>-<arch>.dmg
#         dist/Munrel-Dictate-<version>-<arch>.app.tar.gz   (self-update)
#
# Environment:
#   MUNREL_DICTATE_UPDATE_PUBKEY  compiled in; default packaging/update-pubkey.b64
#   MUNREL_DICTATE_POSTHOG_KEY    compiled in when set (opt-in telemetry)
#   CODESIGN_IDENTITY, APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD   package
#   CARGO_TARGET_DIR              honoured (default: target/)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

VERSION=""
STAGE="all"
ARCH="arm64"
HANDOFF=""
UNSIGNED=0

die() { echo "error: $*" >&2; exit 1; }
log() { echo "==> $*"; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version) shift; VERSION="${1:-}" ;;
        --stage) shift; STAGE="${1:-}" ;;
        --arch) shift; ARCH="${1:-}" ;;
        --handoff) shift; HANDOFF="${1:-}" ;;
        --unsigned) UNSIGNED=1 ;;
        -h|--help) sed -n '3,35p' "$0"; exit 0 ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done

[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--version X.Y.Z required"
case "$STAGE" in build|notices|package|all) ;; *) die "--stage build|notices|package|all" ;; esac
case "$ARCH" in
    arm64) TARGET="aarch64-apple-darwin" ;;
    x64) TARGET="x86_64-apple-darwin" ;;
    *) die "--arch arm64|x64" ;;
esac
[ "$(uname -s)" = "Darwin" ] || die "the macOS release builds on macOS"

CARGO_VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' Cargo.toml | head -n1)"
[ "$CARGO_VERSION" = "$VERSION" ] || die "version $VERSION does not match Cargo.toml ($CARGO_VERSION)"

# The update channel's public key: without it the app could never verify an
# update. It is public (packaging/update-pubkey.b64, the one every release
# carries); the release workflow checks its secret copy against the file.
if [ -z "${MUNREL_DICTATE_UPDATE_PUBKEY:-}" ]; then
    MUNREL_DICTATE_UPDATE_PUBKEY="$(tr -d '[:space:]' < packaging/update-pubkey.b64)"
fi
[ -n "$MUNREL_DICTATE_UPDATE_PUBKEY" ] || die "empty update public key: this release could not update itself"
export MUNREL_DICTATE_UPDATE_PUBKEY

BIN_DIR="${CARGO_TARGET_DIR:-target}/${TARGET}/release"
RUNTIME_DIR="build/scribe-runtime-macos-${ARCH}"

# Stage the pinned Scribe runtime, unless the very same pin is already staged.
fetch_scribe_runtime() {
    local want
    want="$(./scripts/fetch-scribe-runtime.sh --platform "macos-${ARCH}" --dry-run \
        | sed -n 's/.*"sha256": *"\([0-9a-f]*\)".*/\1/p')"
    if [ -n "$want" ] && [ -f "${RUNTIME_DIR}/.runtime.json" ] \
        && grep -q "\"sha256\": \"${want}\"" "${RUNTIME_DIR}/.runtime.json"; then
        log "Scribe runtime already staged (${want:0:12}…)"
        return
    fi
    ./scripts/fetch-scribe-runtime.sh --platform "macos-${ARCH}" --stage-dir "$RUNTIME_DIR"
}

stage_build() {
    log "build: VAD, Scribe runtime, app and update helper (${TARGET})"
    ./scripts/fetch-default-model.sh --manifest assets/models/vad-model.json
    fetch_scribe_runtime
    cargo build --release --locked --target "$TARGET"
    cargo build --release --locked --target "$TARGET" -p munrel-update-helper
    if [ -n "$HANDOFF" ]; then
        local vad
        vad="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["file"])' assets/models/vad-model.json)"
        local paths=("${BIN_DIR}/munrel-dictate" "${BIN_DIR}/munrel-update-helper" "$RUNTIME_DIR" "assets/models/${vad}")
        [ -d "${BIN_DIR}/transcribe-libs" ] && paths+=("${BIN_DIR}/transcribe-libs")
        shopt -s nullglob
        local lib
        for lib in "${BIN_DIR}"/*.dylib; do paths+=("$lib"); done
        shopt -u nullglob
        mkdir -p "$(dirname "$HANDOFF")"
        tar -cf "$HANDOFF" "${paths[@]}"
        log "handoff: $HANDOFF"
    fi
}

stage_notices() {
    log "notices: THIRD_PARTY_LICENSES.txt"
    if ! cargo about --version >/dev/null 2>&1; then
        cargo install cargo-about --locked --features cli
    fi
    ./scripts/third-party-licenses.sh
}

stage_package() {
    if [ -n "$HANDOFF" ]; then
        [ -f "$HANDOFF" ] || die "handoff missing: $HANDOFF"
        tar -xf "$HANDOFF"
    fi
    log "package: app, DMG, update archive"
    local binary="${BIN_DIR}/munrel-dictate"
    case "$binary" in /*) ;; *) binary="${REPO_ROOT}/${binary}" ;; esac
    local args=(--arch "$ARCH" --version "$VERSION" --binary "$binary" --scribe-runtime "$RUNTIME_DIR")
    if [ "$UNSIGNED" = 1 ]; then
        echo "warning: UNSIGNED build: never published" >&2
        args+=(--dry-run)
    fi
    ./scripts/package-macos.sh "${args[@]}"
    COPYFILE_DISABLE=1 tar -czf "dist/Munrel-Dictate-${VERSION}-${ARCH}.app.tar.gz" \
        -C "dist/build-${ARCH}" "Munrel Dictate.app"
    log "dist/Munrel-Dictate-${VERSION}-${ARCH}.dmg"
    log "dist/Munrel-Dictate-${VERSION}-${ARCH}.app.tar.gz"
}

case "$STAGE" in
    build) stage_build ;;
    notices) stage_notices ;;
    package) stage_package ;;
    all) stage_build; stage_notices; stage_package ;;
esac
