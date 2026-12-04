#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Licence policy check for Munrel Dictate.
#
# Reads the real dependency graph (`cargo metadata`), keeps what the app links
# (normal and build dependencies of munrel-dictate-app), evaluates every SPDX
# licence expression with its real semantics (OR = one allowed alternative is
# enough, AND = every term must be allowed, WITH = licence plus exception) and
# fails if one cannot be satisfied. The rules live in scripts/license_policy.py
# (tested by scripts/tests/test_license_policy.py).
#
#   ./scripts/check-license-policy.sh                     # check, print inventory
#   ./scripts/check-license-policy.sh --quiet             # only the verdict
#   ./scripts/check-license-policy.sh --json              # machine-readable
#   ./scripts/check-license-policy.sh --metadata FILE     # use saved metadata
#
# `cargo metadata` runs with --locked when the workspace has a Cargo.lock, and
# without it otherwise (cargo then resolves the latest compatible versions).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

ROOT_PACKAGE="munrel-dictate-app"
PY_ARGS=()
METADATA_IN=""
QUIET=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --quiet) QUIET=1; PY_ARGS+=(--quiet) ;;
        --json)  PY_ARGS+=(--json) ;;
        --metadata)
            shift
            [ "$#" -gt 0 ] || { echo "error: --metadata needs a file" >&2; exit 2; }
            METADATA_IN="$1"
            ;;
        -h|--help)
            sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) echo "error: unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

command -v python3 >/dev/null 2>&1 || { echo "error: python3 not found" >&2; exit 1; }

if [ -n "$METADATA_IN" ]; then
    METADATA="$METADATA_IN"
else
    command -v cargo >/dev/null 2>&1 || { echo "error: cargo not found" >&2; exit 1; }
    METADATA="$(mktemp "${TMPDIR:-/tmp}/munrel-license-metadata.XXXXXX")"
    trap 'rm -f "$METADATA"' EXIT INT TERM
    LOCK_ARGS=()
    WORKSPACE_ROOT="$(dirname "$(cargo locate-project --workspace --message-format plain)")"
    if [ -f "$WORKSPACE_ROOT/Cargo.lock" ]; then
        LOCK_ARGS=(--locked)
    else
        echo "note: no Cargo.lock in $WORKSPACE_ROOT — resolving without --locked" >&2
    fi
    [ "$QUIET" -eq 1 ] || echo "==> reading dependency graph (cargo metadata)"
    cargo metadata --format-version 1 ${LOCK_ARGS[@]+"${LOCK_ARGS[@]}"} >"$METADATA"
fi

python3 -I "$SCRIPT_DIR/license_policy.py" ${PY_ARGS[@]+"${PY_ARGS[@]}"} --root "$ROOT_PACKAGE" "$METADATA"
