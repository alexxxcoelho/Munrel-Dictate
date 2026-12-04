#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Enforce the dual-licence SPDX header on every source file of the Project.
#
# Which files are in scope is defined once, in scripts/spdx-scope.sh (also used
# to stamp the vendored engine crates when this repository is generated):
# third-party code under vendor/patches/, vendored crates that declare their
# own licence, generated manifests, licence texts and fonts are out of scope.
#
#   ./scripts/check-spdx-headers.sh                  # check the whole tree
#   ./scripts/check-spdx-headers.sh --fix            # prepend where missing
#   ./scripts/check-spdx-headers.sh --fix vendor     # fix only under vendor/
#   ./scripts/check-spdx-headers.sh --root DIR       # check another tree
#   ./scripts/check-spdx-headers.sh --list           # print the files in scope
#
# `--fix` only prepends the comment line (after a shebang when there is one).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=spdx-scope.sh
. "$SCRIPT_DIR/spdx-scope.sh"

ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
FIX=0
LIST=0
SUBDIR=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --fix) FIX=1 ;;
        --list) LIST=1 ;;
        --root)
            shift
            [ "$#" -gt 0 ] || { echo "error: --root needs a directory" >&2; exit 2; }
            ROOT="$(cd "$1" && pwd)"
            ;;
        -h|--help) sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        -*) echo "error: unknown argument: $1" >&2; exit 2 ;;
        *) SUBDIR="${1%/}" ;;
    esac
    shift
done

missing=0
checked=0

while IFS= read -r -d '' rel; do
    if [ "$LIST" -eq 1 ]; then
        printf '%s\n' "$rel"
        continue
    fi
    checked=$((checked + 1))
    if spdx_has_header "$ROOT/$rel"; then
        continue
    fi
    if [ "$FIX" -eq 1 ]; then
        spdx_add_header "$ROOT/$rel" "$rel"
        echo "  fixed: $rel" >&2
    else
        missing=$((missing + 1))
        echo "missing SPDX header: $rel" >&2
    fi
done < <(spdx_list_files "$ROOT" "$SUBDIR")

[ "$LIST" -eq 0 ] || exit 0

echo "spdx: ${checked} file(s) checked, ${missing} missing"

if [ "$missing" -gt 0 ]; then
    exit 1
fi
