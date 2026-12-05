#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Generate THIRD_PARTY_LICENSES.txt for a release build.
#
# This is a release/CI tool: it shells out to cargo and cargo-about and must not
# be run casually. It is NOT run by the application, and never at build time of
# a local `cargo build`.
#
#   cargo install cargo-about --locked --features cli
#   ./scripts/third-party-licenses.sh                    # writes the file
#   ./scripts/third-party-licenses.sh --dry-run          # print the plan
#   ./scripts/third-party-licenses.sh --output /tmp/x    # different target
#
# Fail-closed:
#   * the licence policy check runs first and stops on a denied dependency;
#   * `cargo about generate --fail` stops on a licence it cannot resolve
#     (`accepted` in about.toml; Slint resolves to its GPL-3.0-only option);
#   * the result is rejected if it is empty, or if it still contains a
#     `LicenseRef-` term after the clarify pass.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

OUTPUT="THIRD_PARTY_LICENSES.txt"
DRY_RUN=0
TEMPLATE="packaging/licenses/third-party-licenses.hbs"

usage() {
    cat <<'EOF'
Usage: third-party-licenses.sh [--output PATH] [--dry-run]

  --output PATH  Where to write the notice file. Default: THIRD_PARTY_LICENSES.txt
  --dry-run      Run the policy check only, print what would be generated.
  -h, --help     Show this help.

Requires: cargo, python3, and cargo-about (`cargo install cargo-about --locked --features cli`).
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --output) shift; [ "$#" -gt 0 ] || { echo "error: --output needs a value" >&2; exit 2; }; OUTPUT="$1" ;;
        --dry-run) DRY_RUN=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

log()  { echo "==> $*"; }
die()  { echo "error: $*" >&2; exit 1; }

[ -f about.toml ] || die "about.toml not found in $REPO_ROOT"
[ -f "$TEMPLATE" ] || die "template not found: $TEMPLATE"

command -v cargo >/dev/null 2>&1 || die "cargo not found"
command -v python3 >/dev/null 2>&1 || die "python3 not found (needed by the policy check)"

log "checking licence policy"
./scripts/check-license-policy.sh --quiet

if ! cargo about --version >/dev/null 2>&1; then
    die "cargo-about is not installed. Install it with: cargo install cargo-about --locked --features cli"
fi

# Same rule as the policy check: --locked only when the workspace has a lockfile.
LOCK_ARGS=()
WORKSPACE_ROOT="$(dirname "$(cargo locate-project --workspace --message-format plain)")"
[ ! -f "$WORKSPACE_ROOT/Cargo.lock" ] || LOCK_ARGS=(--locked)

ABOUT_VERSION="$(cargo about --version 2>/dev/null | head -n 1)"
log "cargo-about: ${ABOUT_VERSION}"

if [ "$DRY_RUN" -eq 1 ]; then
    cat <<EOF

--dry-run: nothing was generated.
Would run:
  cargo about generate '${TEMPLATE}' \\
      --config about.toml \\
      --output-file '${OUTPUT}' --fail ${LOCK_ARGS[*]-}
Then it would check that '${OUTPUT}' is not empty and contains no unresolved
LicenseRef- term, and print the number of licence sections.

The file is a release artifact: it is copied into the bundle by
scripts/package-macos.sh and scripts/package-windows.ps1, and is not committed
(it changes with every dependency update).
EOF
    exit 0
fi

log "generating ${OUTPUT}"
cargo about generate "$TEMPLATE" \
    --config about.toml \
    --output-file "$OUTPUT" \
    --fail ${LOCK_ARGS[@]+"${LOCK_ARGS[@]}"}

[ -s "$OUTPUT" ] || die "generated $OUTPUT is empty"

if grep -q 'LicenseRef-' "$OUTPUT"; then
    echo "error: $OUTPUT still contains an unresolved LicenseRef- term:" >&2
    grep -n 'LicenseRef-' "$OUTPUT" | head -n 20 >&2
    die "add a clarify entry for that crate in about.toml, or drop the dependency"
fi

SECTIONS="$(grep -c '^-\{20,\}$' "$OUTPUT" || true)"
BYTES="$(wc -c <"$OUTPUT" | tr -d ' ')"
log "wrote ${OUTPUT} (${BYTES} bytes, ${SECTIONS} section markers)"
log "done — copy it into the bundle with the packaging script"
