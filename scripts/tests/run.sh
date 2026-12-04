#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Tests of the licence and packaging tooling (no cargo, no network):
#   bash scripts/tests/run.sh

set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
python3 -I -B "$HERE/test_license_policy.py"
bash "$HERE/test-spdx-headers.sh"
bash "$HERE/test-packaging-notices.sh"
bash "$HERE/test-pinned-downloads.sh"
