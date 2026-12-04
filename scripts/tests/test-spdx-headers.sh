#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Tests of scripts/check-spdx-headers.sh and scripts/spdx-scope.sh: which files
# are checked, which are left alone, and what --fix writes.

set -euo pipefail

SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CHECK="$SCRIPTS/check-spdx-headers.sh"
HEADER="SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial"
TREE="$(mktemp -d "${TMPDIR:-/tmp}/spdx-test.XXXXXX")"
trap 'rm -rf "$TREE"' EXIT

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
expect_listed()     { grep -qxF "$1" "$TREE.list" || fail "$1 should be in scope"; }
expect_not_listed() { ! grep -qxF "$1" "$TREE.list" || fail "$1 should be out of scope"; }

put() { mkdir -p "$(dirname "$TREE/$1")"; printf '%b' "$2" >"$TREE/$1"; }

# Product files.
put "src/good.rs"                         "// $HEADER\nfn main() {}\n"
put "src/missing.rs"                      "fn main() {}\n"
put "scripts/run.sh"                      "#!/usr/bin/env bash\n# $HEADER\necho\n"
put "ui/app.slint"                        "// $HEADER\n"
put "LICENSE"                             "GNU AFFERO GENERAL PUBLIC LICENSE\n"
put "packaging/licenses/GPL-3.0-only.txt" "GPL text\n"
put "assets/fonts/x.toml"                 "not ours\n"
put "scripts/public-surface.toml"         "[crates]\n"
put "docs/readme.md"                      "markdown is exempt\n"
put "data.json"                           "{}\n"
put "target/debug/build.rs"               "build output\n"
# A vendored Munrel crate: in scope, its manifest is generated.
put "vendor/engine/Cargo.toml"            "[package]\nname = \"engine\"\nlicense = \"AGPL-3.0-only OR LicenseRef-Munrel-Commercial\"\n"
put "vendor/engine/src/lib.rs"            "pub fn f() {}\n"
put "vendor/engine/tools/gen.py"          "#!/usr/bin/env python3\nprint()\n"
# A vendored crate with no licence field: ours too.
put "vendor/bare/Cargo.toml"              "[package]\nname = \"bare\"\n"
put "vendor/bare/src/lib.rs"              "pub fn g() {}\n"
# A vendored crate with its own licence: never ours.
put "vendor/mit-crate/Cargo.toml"         "[package]\nname = \"mit-crate\"\nlicense = \"MIT\"\n"
put "vendor/mit-crate/src/lib.rs"         "pub fn h() {}\n"
# Patched third-party crates.
put "vendor/patches/rdev/src/lib.rs"      "pub fn i() {}\n"
put "vendor/patches/rdev/Cargo.toml"      "[package]\n"

bash "$CHECK" --root "$TREE" --list >"$TREE.list"

for rel in src/good.rs src/missing.rs scripts/run.sh ui/app.slint \
           vendor/engine/src/lib.rs vendor/engine/tools/gen.py vendor/bare/src/lib.rs; do
    expect_listed "$rel"
done
for rel in LICENSE packaging/licenses/GPL-3.0-only.txt assets/fonts/x.toml \
           scripts/public-surface.toml docs/readme.md data.json target/debug/build.rs \
           vendor/engine/Cargo.toml vendor/bare/Cargo.toml vendor/mit-crate/src/lib.rs \
           vendor/mit-crate/Cargo.toml vendor/patches/rdev/src/lib.rs vendor/patches/rdev/Cargo.toml; do
    expect_not_listed "$rel"
done

# The check reports exactly the four files without a header.
if bash "$CHECK" --root "$TREE" >"$TREE.out" 2>&1; then
    fail "check should fail on missing headers"
fi
grep -q "4 missing" "$TREE.out" || fail "expected 4 missing, got: $(tail -1 "$TREE.out")"

# --fix vendor fixes vendor/ only, with the right comment for each language.
bash "$CHECK" --root "$TREE" --fix vendor >/dev/null 2>&1
[ "$(sed -n 1p "$TREE/vendor/engine/src/lib.rs")" = "// $HEADER" ] || fail "rust header after --fix"
[ "$(sed -n 1p "$TREE/vendor/engine/tools/gen.py")" = "#!/usr/bin/env python3" ] || fail "shebang moved"
[ "$(sed -n 2p "$TREE/vendor/engine/tools/gen.py")" = "# $HEADER" ] || fail "python header after --fix"
[ "$(sed -n 1p "$TREE/vendor/mit-crate/src/lib.rs")" = "pub fn h() {}" ] || fail "MIT crate was stamped"
[ "$(sed -n 1p "$TREE/vendor/patches/rdev/src/lib.rs")" = "pub fn i() {}" ] || fail "patch was stamped"
[ "$(sed -n 1p "$TREE/src/missing.rs")" = "fn main() {}" ] || fail "--fix vendor touched src/"

# The product file is still missing; after fixing it the tree passes.
bash "$CHECK" --root "$TREE" >"$TREE.out" 2>&1 && fail "src/missing.rs should still fail"
bash "$CHECK" --root "$TREE" --fix >/dev/null 2>&1
bash "$CHECK" --root "$TREE" >"$TREE.out" 2>&1 || fail "tree should pass after --fix: $(cat "$TREE.out")"

rm -f "$TREE.list" "$TREE.out"
if [ "$failures" -gt 0 ]; then
    echo "spdx tests: $failures failure(s)" >&2
    exit 1
fi
echo "spdx tests: OK"
