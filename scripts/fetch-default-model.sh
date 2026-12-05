#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Download a bundled model (the default speech model, or with --manifest the
# voice-activity detector), verify its size and SHA-256, and install it under
# assets/models/. Never runs as part of a normal build: CI
# packaging calls it explicitly, and a developer runs it once.
#
# The single source of truth is the manifest (default:
# assets/models/default-model.json; assets/models/vad-model.json for the VAD) — this script
# hardcodes no file name, URL, size or digest. It reads them from the manifest
# and verifies all three (size, SHA-256, and that the file name is a plain file
# name, not a path).
#
# Fail-closed rules:
#   * the pin in the manifest must be a real 64-hex digest, otherwise nothing is
#     downloaded and the script exits non-zero;
#   * a size or checksum mismatch deletes the download and exits non-zero;
#   * the model binary is never committed (.gitignore excludes it).
#
# Usage:
#   ./scripts/fetch-default-model.sh [--dry-run] [--force] [--check-only]
#                                    [--out-dir DIR] [--manifest FILE]

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST="${REPO_ROOT}/assets/models/default-model.json"

DRY_RUN=0
FORCE=0
CHECK_ONLY=0
OUT_DIR="${REPO_ROOT}/assets/models"

usage() {
    cat <<'EOF'
Usage: fetch-default-model.sh [options]

  --dry-run      Print what would be downloaded and verified, change nothing.
  --force        Re-download even if a verified file is already present.
  --check-only   Verify the existing file, download nothing.
  --out-dir DIR  Install into DIR instead of assets/models/.
  --manifest F   Read the pin from F (e.g. assets/models/vad-model.json).
  -h, --help     Show this help.

Everything about the model (file name, URL, size, SHA-256, licence) comes from
the manifest (assets/models/default-model.json unless --manifest).
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dry-run)    DRY_RUN=1 ;;
        --force)      FORCE=1 ;;
        --check-only) CHECK_ONLY=1 ;;
        --out-dir)    shift; [ "$#" -gt 0 ] || { echo "error: --out-dir needs a value" >&2; exit 2; }; OUT_DIR="$1" ;;
        --manifest)   shift; [ "$#" -gt 0 ] || { echo "error: --manifest needs a value" >&2; exit 2; }; MANIFEST="$1" ;;
        -h|--help)    usage; exit 0 ;;
        *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

die() { echo "error: $*" >&2; exit 1; }
log() { echo "==> $*"; }

# --- platform helpers ------------------------------------------------------
file_size() {
    # $1 = path
    if stat -f%z "$1" >/dev/null 2>&1; then
        stat -f%z "$1"
    else
        stat -c%s "$1"
    fi
}

sha256_of() {
    # $1 = path; prints lowercase hex
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "no sha256sum and no shasum: cannot verify the model"
    fi
}

is_hex64() {
    case "$1" in
        *[!0-9a-fA-F]*|'') return 1 ;;
    esac
    [ "${#1}" -eq 64 ]
}

# --- read the manifest (no jq dependency) ----------------------------------
[ -f "$MANIFEST" ] || die "manifest not found: $MANIFEST"
command -v python3 >/dev/null 2>&1 || die "python3 is required to read $MANIFEST"

MODEL_ID=""
MODEL_FILE=""
MODEL_URL=""
MODEL_SHA=""
MODEL_SIZE=""
MODEL_LICENSE=""

MANIFEST_LINES="$(python3 - "$MANIFEST" <<'PY'
import json
import sys

with open(sys.argv[1], "r", encoding="utf-8") as fh:
    manifest = json.load(fh)

# Python on Windows writes "\r\n": the "\r" would stay glued to every value
# ("size_bytes is not a positive integer: 2327524", release v0.2.0).
sys.stdout.reconfigure(newline="\n")

for key in ("id", "file", "url", "sha256", "size_bytes", "license"):
    value = manifest.get(key)
    text = "" if value is None else str(value)
    # The reader below is line/tab based: a value containing either is malformed.
    if "\n" in text or "\t" in text:
        print(f"malformed value for {key}", file=sys.stderr)
        sys.exit(3)
    print(f"{key}\t{text}")
PY
)" || die "could not read $MANIFEST (invalid JSON?)"

while IFS=$'\t' read -r key value; do
    case "$key" in
        id)         MODEL_ID="$value" ;;
        file)       MODEL_FILE="$value" ;;
        url)        MODEL_URL="$value" ;;
        sha256)     MODEL_SHA="$value" ;;
        size_bytes) MODEL_SIZE="$value" ;;
        license)    MODEL_LICENSE="$value" ;;
    esac
done <<<"$MANIFEST_LINES"

[ -n "$MODEL_FILE" ] || die "manifest has no \"file\" entry"
[ -n "$MODEL_URL" ]  || die "manifest has no \"url\" entry"
[ -n "$MODEL_SIZE" ] || die "manifest has no numeric \"size_bytes\" entry"

case "$MODEL_SIZE" in
    *[!0-9]*) die "manifest \"size_bytes\" is not a positive integer: ${MODEL_SIZE}" ;;
esac
[ "$MODEL_SIZE" -gt 0 ] || die "manifest \"size_bytes\" is zero"

case "$MODEL_URL" in
    https://*) ;;
    *) die "manifest \"url\" is not https: ${MODEL_URL}" ;;
esac

case "$MODEL_FILE" in
    */*|*\\*|.|..) die "manifest \"file\" must be a plain file name, got: ${MODEL_FILE}" ;;
esac

TARGET="${OUT_DIR}/${MODEL_FILE}"

log "model:   ${MODEL_ID:-unknown} (${MODEL_FILE})"
log "source:  ${MODEL_URL}"
log "licence: ${MODEL_LICENSE:-unknown}"
log "target:  ${TARGET}"

if ! is_hex64 "$MODEL_SHA"; then
    cat >&2 <<EOF

error: the SHA-256 pin in ${MANIFEST} is not a 64-character
       hex digest: "${MODEL_SHA:-<empty>}"

       Refusing to download anything. Pinning the exact bytes is what makes the
       bundled model reproducible; without it we would be shipping whatever the
       server returned today.

       Fix: download ${MODEL_URL} once by hand, compute its SHA-256
       (shasum -a 256 <file>), and put both the digest and the exact byte size
       in the manifest. Then re-run this script.
EOF
    exit 1
fi

log "sha256:  ${MODEL_SHA}"
log "size:    ${MODEL_SIZE} bytes"

# --- verify a file against the pin ----------------------------------------
verify_file() {
    local path="$1" actual_size actual_sha
    if [ ! -f "$path" ]; then
        echo "missing: $path" >&2
        return 1
    fi
    actual_size="$(file_size "$path")"
    if [ "$actual_size" != "$MODEL_SIZE" ]; then
        echo "size mismatch: expected ${MODEL_SIZE}, got ${actual_size}" >&2
        return 1
    fi
    actual_sha="$(sha256_of "$path")"
    if [ "$actual_sha" != "$MODEL_SHA" ]; then
        echo "sha256 mismatch: expected ${MODEL_SHA}, got ${actual_sha}" >&2
        return 1
    fi
    return 0
}

if [ -f "$TARGET" ] && [ "$FORCE" -eq 0 ]; then
    log "file already present, verifying"
    if verify_file "$TARGET"; then
        log "verified — nothing to do"
        exit 0
    fi
    if [ "$CHECK_ONLY" -eq 1 ]; then
        die "existing file does not match the pin"
    fi
    log "existing file is wrong, it will be replaced"
fi

if [ "$CHECK_ONLY" -eq 1 ]; then
    die "no verified file at $TARGET"
fi

if [ "$DRY_RUN" -eq 1 ]; then
    cat <<EOF

--dry-run: nothing was downloaded or written.
Would run:
  curl --fail --location --retry 3 --proto '=https' --tlsv1.2 \\
       --output '${TARGET}.part' '${MODEL_URL}'
  verify size ${MODEL_SIZE} bytes and sha256 ${MODEL_SHA}
  mv '${TARGET}.part' '${TARGET}'
  rm -f '${TARGET}.part' on any failure

Then the packaging script copies it into the application bundle as
models/${MODEL_FILE}.
EOF
    exit 0
fi

command -v curl >/dev/null 2>&1 || die "curl is required"
mkdir -p "$OUT_DIR"

PART="${TARGET}.part"
cleanup() { rm -f "$PART"; }
trap cleanup EXIT INT TERM

log "downloading"
curl --fail --location --retry 3 --retry-delay 2 \
     --proto '=https' --tlsv1.2 \
     --output "$PART" \
     "$MODEL_URL"

log "verifying"
verify_file "$PART" || die "downloaded file failed verification; nothing was installed"

mv "$PART" "$TARGET"
log "installed ${TARGET}"
log "done"
