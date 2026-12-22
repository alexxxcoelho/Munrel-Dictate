#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# The files a release downloads (Scribe runtime, bundled speech model, VAD) are
# pinned and fail closed, and the packaging ships all three. No network: every
# check is a dry run, a refused archive, or a read of the scripts.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
RUNTIME="$ROOT/scripts/fetch-scribe-runtime.sh"
MODEL="$ROOT/scripts/fetch-default-model.sh"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/pinned-tests.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
has() { grep -qE -- "$2" "$ROOT/$1" || fail "$1: expected /$2/"; }

# --- runtime: one pin per platform, same release ----------------------------
for platform in macos-arm64 macos-x64 windows-x64; do
    json="$(bash "$RUNTIME" --platform "$platform" --dry-run)" || { fail "$platform: dry run failed"; continue; }
    python3 -I - "$platform" "$json" <<'PY' || fail "$platform: bad pin"
import json, re, sys
platform, pin = sys.argv[1], json.loads(sys.argv[2])
assert pin["release"] == "b11617", pin
assert re.fullmatch(r"[0-9a-f]{64}", pin["sha256"]), pin
assert pin["size_bytes"] > 1_000_000, pin
assert pin["url"] == f"https://github.com/ggml-org/llama.cpp/releases/download/b11617/{pin['asset']}", pin
assert pin["binary"] == ("llama-server.exe" if platform.startswith("windows") else "llama-server"), pin
PY
done

# An unknown or missing platform is a usage error, not a silent skip.
if bash "$RUNTIME" --platform linux-riscv --dry-run >/dev/null 2>&1; then fail "unknown platform accepted"; fi
if bash "$RUNTIME" --dry-run >/dev/null 2>&1; then fail "missing --platform accepted"; fi

# A wrong archive is refused and stages nothing; an existing stage survives.
stage="$WORK/stage"
mkdir -p "$stage"
echo keep > "$stage/marker"
echo "not llama.cpp" > "$WORK/small.tar.gz"
if bash "$RUNTIME" --platform macos-arm64 --archive "$WORK/small.tar.gz" --stage-dir "$stage" >/dev/null 2>&1; then
    fail "an archive of the wrong size was accepted"
fi
size="$(bash "$RUNTIME" --platform windows-x64 --dry-run | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["size_bytes"])')"
python3 -I -c 'import sys; open(sys.argv[1], "wb").truncate(int(sys.argv[2]))' "$WORK/same-size.zip" "$size"
if bash "$RUNTIME" --platform windows-x64 --archive "$WORK/same-size.zip" --stage-dir "$stage" >/dev/null 2>&1; then
    fail "an archive with the right size but the wrong SHA-256 was accepted"
fi
[ -f "$stage/marker" ] || fail "a refused archive touched the existing stage"
[ ! -e "$stage/llama-server.exe" ] || fail "a refused archive was staged"

# --- bundled model and VAD: pinned manifests, fail-closed fetch -------------
for manifest in assets/models/default-model.json assets/models/vad-model.json; do
    bash "$MODEL" --manifest "$ROOT/$manifest" --dry-run --out-dir "$WORK/models" >/dev/null \
        || fail "$manifest: dry run failed"
done
python3 -I - "$ROOT/assets/models/default-model.json" "$WORK/unpinned.json" <<'PY'
import json, sys
m = json.load(open(sys.argv[1], encoding="utf-8"))
m["sha256"] = ""
json.dump(m, open(sys.argv[2], "w", encoding="utf-8"))
PY
if bash "$MODEL" --manifest "$WORK/unpinned.json" --dry-run --out-dir "$WORK/models" >/dev/null 2>&1; then
    fail "an unpinned manifest was accepted"
fi
[ ! -e "$WORK/models" ] || [ -z "$(ls -A "$WORK/models")" ] || fail "a dry run wrote a model"

# --- packaging ships the three of them --------------------------------------
has scripts/package-macos.sh 'VAD_MANIFEST="assets/models/vad-model.json"'
has scripts/package-macos.sh 'cp "\$VAD_PATH" "\$\{CONTENTS\}/Resources/models/\$\{VAD_FILE\}"'
has scripts/package-macos.sh '--scribe-runtime DIR is required'
has scripts/package-macos.sh 'Resources/scribe-runtime'
has scripts/package-windows.ps1 'vad-model.json'
has scripts/package-windows.ps1 'ScribeRuntimeDir is required'
has packaging/windows/dictate.nsi 'SectionIn RO'
# The workflow only calls the two release build scripts (also run by a local
# release): the downloads are fetched and handed to packaging in there.
has .github/workflows/release.yml 'release-build\.sh .*--stage build'
has .github/workflows/release.yml 'release-build\.ps1 .*-Stage build'
has .github/workflows/release.yml 'release-build\.ps1 .*-Stage package'
has scripts/release-build.sh 'fetch-default-model\.sh --manifest assets/models/vad-model\.json'
has scripts/release-build.sh 'fetch-scribe-runtime\.sh --platform "macos-\$\{ARCH\}" --stage-dir'
has scripts/release-build.sh '--scribe-runtime "\$RUNTIME_DIR"'
has scripts/release-build.ps1 'fetch-default-model\.sh @\("--manifest", "assets/models/vad-model\.json"\)'
has scripts/release-build.ps1 'fetch-scribe-runtime\.sh @\("--platform", "windows-x64", "--stage-dir"'
has scripts/release-build.ps1 '-ScribeRuntimeDir \$RuntimeDir'

if [ "$failures" -gt 0 ]; then
    echo "pinned download tests: $failures failure(s)" >&2
    exit 1
fi
echo "pinned download tests: OK"
