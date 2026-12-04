#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Every release ships NOTICE ("Powered by Munrel", AGPL-3.0 section 7(b), and
# the upstream model attributions) and THIRD_PARTY_LICENSES.txt, on macOS and on
# Windows, where the About page looks for them.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
has() { grep -qE -- "$2" "$ROOT/$1" || fail "$1: expected /$2/"; }

# macOS: copied into Contents/Resources (src/core/notices.rs looks there).
has scripts/package-macos.sh 'cp NOTICE "\$\{CONTENTS\}/Resources/NOTICE"'
has scripts/package-macos.sh 'cp "\$NOTICES" "\$\{CONTENTS\}/Resources/THIRD_PARTY_LICENSES.txt"'
has scripts/package-macos.sh 'NOTICES="\$\{REPO_ROOT\}/THIRD_PARTY_LICENSES.txt"'

# Windows: staged into licenses\ (and the installer copies licenses\*.*).
has scripts/package-windows.ps1 'foreach \(\$doc in @\(.*"NOTICE".*\)\)'
has scripts/package-windows.ps1 'licenses\\THIRD_PARTY_LICENSES.txt'
has packaging/windows/dictate.nsi 'File /r "\$\{STAGE_DIR\}\\licenses\\\*\.\*"'

# The notices themselves.
[ -s "$ROOT/NOTICE" ] || fail "NOTICE is missing"
grep -q "Powered by Munrel" "$ROOT/NOTICE" || fail "NOTICE lost the 7(b) attribution"
grep -q 'pub const NOTICE_FILE: &str = "NOTICE";' "$ROOT/src/core/notices.rs" || fail "About page lookup missing"

if [ "$failures" -gt 0 ]; then
    echo "packaging notice tests: $failures failure(s)" >&2
    exit 1
fi
echo "packaging notice tests: OK"
