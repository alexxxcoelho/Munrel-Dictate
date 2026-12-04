#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Assemble, sign, notarise and package Munrel Dictate for macOS.
#
# The build is done by CI (`cargo build --release`); this script starts from an
# existing binary and produces a DMG. It never compiles anything.
#
#   ./scripts/package-macos.sh --arch arm64
#   ./scripts/package-macos.sh --arch x64 --dry-run
#
# Required environment (real runs only; --dry-run assembles unsigned):
#   CODESIGN_IDENTITY     "Developer ID Application: … (TEAMID)"
#   APPLE_ID              Apple ID used for notarisation
#   APPLE_TEAM_ID         Team identifier
#   APPLE_APP_PASSWORD    App-specific password for notarisation
#
# Output: dist/Munrel-Dictate-<version>-<arch>.dmg
#
# Fail-closed: a missing VAD, a missing licence text, a wrong binary
# architecture or a missing credential stops the run. There is no "unsigned
# release" path outside --dry-run.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

APP_NAME="Munrel Dictate"
BUNDLE_ID="ch.munrel.dictate"
EXECUTABLE="munrel-dictate"
VAD_MANIFEST="assets/models/vad-model.json"

ARCH=""
VERSION=""
BINARY=""
OUT_DIR="${REPO_ROOT}/dist"
SCRIBE_RUNTIME_DIR=""
DRY_RUN=0
SKIP_NOTARIZE=0
ALLOW_MISSING_NOTICES=0
WITHOUT_SCRIBE_RUNTIME=0

usage() {
    cat <<'EOF'
Usage: package-macos.sh --arch arm64|x64 [options]

  --arch arm64|x64       Target architecture of the binary (required).
  --version X.Y.Z        Override the version read from Cargo.toml.
  --binary PATH          Use this binary (default: target/release/munrel-dictate).
  --output-dir DIR       Where to write the .app and the DMG (default: dist/).
  --scribe-runtime DIR   The llama-server bundle staged by fetch-scribe-runtime.sh,
                         copied into Resources/scribe-runtime (required).
  --without-scribe-runtime
                         Package without Scribe's runtime (local smoke test only;
                         the build cannot clean text and must not be published).
  --skip-notarize        Sign but do not notarise (local smoke test only; the
                         resulting DMG must not be published).
  --allow-missing-notices
                         Continue when THIRD_PARTY_LICENSES.txt has not been
                         generated (local smoke test only).
  --dry-run              Assemble the .app and the DMG unsigned, print the steps
                         that were skipped, change nothing outside dist/.
  -h, --help             Show this help.

Environment: CODESIGN_IDENTITY, APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD.
BUILD_NUMBER optionally sets CFBundleVersion (default: 1).
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --arch)      shift; [ "$#" -gt 0 ] || { echo "error: --arch needs a value" >&2; exit 2; }; ARCH="$1" ;;
        --version)   shift; [ "$#" -gt 0 ] || { echo "error: --version needs a value" >&2; exit 2; }; VERSION="$1" ;;
        --binary)    shift; [ "$#" -gt 0 ] || { echo "error: --binary needs a value" >&2; exit 2; }; BINARY="$1" ;;
        --output-dir) shift; [ "$#" -gt 0 ] || { echo "error: --output-dir needs a value" >&2; exit 2; }; OUT_DIR="$1" ;;
        --scribe-runtime) shift; [ "$#" -gt 0 ] || { echo "error: --scribe-runtime needs a value" >&2; exit 2; }; SCRIBE_RUNTIME_DIR="$1" ;;
        --without-scribe-runtime) WITHOUT_SCRIBE_RUNTIME=1 ;;
        --skip-notarize) SKIP_NOTARIZE=1 ;;
        --allow-missing-notices) ALLOW_MISSING_NOTICES=1 ;;
        --dry-run)   DRY_RUN=1 ;;
        -h|--help)   usage; exit 0 ;;
        *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

log()  { echo "==> $*"; }
warn() { echo "warning: $*" >&2; }
die()  { echo "error: $*" >&2; exit 1; }

[ "$(uname -s)" = "Darwin" ] || die "this script only runs on macOS"

case "$ARCH" in
    arm64|x64) ;;
    "") die "--arch is required (arm64 or x64)" ;;
    *) die "--arch must be arm64 or x64, got: $ARCH" ;;
esac

# --- version --------------------------------------------------------------
if [ -z "$VERSION" ]; then
    VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' Cargo.toml | head -n 1)"
fi
[ -n "$VERSION" ] || die "cannot read the version from Cargo.toml; pass --version"
case "$VERSION" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *) die "version does not look like X.Y.Z: $VERSION" ;;
esac

BUILD_NUMBER="${BUILD_NUMBER:-1}"
log "version: ${VERSION} (build ${BUILD_NUMBER}), arch ${ARCH}"

# --- binary -----------------------------------------------------------------
if [ -z "$BINARY" ]; then
    BINARY="${REPO_ROOT}/target/release/${EXECUTABLE}"
fi
[ -f "$BINARY" ] || die "binary not found: ${BINARY} (build it first: cargo build --release --target …)"
[ -x "$BINARY" ] || die "binary is not executable: ${BINARY}"
# The update helper (crate munrel-update-helper), built beside the app's binary:
# it swaps the app for a downloaded update once the app has quit.
UPDATE_HELPER="$(dirname "$BINARY")/munrel-update-helper"
[ -x "$UPDATE_HELPER" ] || die "update helper not found: ${UPDATE_HELPER} (cargo build --release -p munrel-update-helper)"

EXPECTED_ARCH="arm64"
if [ "$ARCH" = "x64" ]; then
    EXPECTED_ARCH="x86_64"
fi
if command -v lipo >/dev/null 2>&1; then
    if ! lipo -archs "$BINARY" 2>/dev/null | tr ' ' '\n' | grep -qx "$EXPECTED_ARCH"; then
        die "binary ${BINARY} does not contain ${EXPECTED_ARCH} (lipo says: $(lipo -archs "$BINARY" 2>/dev/null || echo unknown))"
    fi
else
    warn "lipo not available; skipping the architecture check"
fi
log "binary:  ${BINARY}"

# --- no speech model in the bundle -------------------------------------------
# Every speech model is installed from the catalogue at first launch (the
# onboarding's model step); only the small Silero VAD below ships with the app.
command -v python3 >/dev/null 2>&1 || die "python3 is required to read ${VAD_MANIFEST}"

fetch_sha() {
    if command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "shasum not available"
    fi
}

# --- bundled voice-activity detector (Silero), same pin rules ----------------
[ -f "$VAD_MANIFEST" ] || die "missing ${VAD_MANIFEST}"
VAD_FIELDS="$(python3 - "$VAD_MANIFEST" <<'PY'
import json
import sys

with open(sys.argv[1], "r", encoding="utf-8") as fh:
    m = json.load(fh)
print("\t".join(str(m.get(key) or "") for key in ("file", "sha256", "size_bytes")))
PY
)" || die "cannot parse ${VAD_MANIFEST}"
IFS=$'\t' read -r VAD_FILE VAD_SHA VAD_SIZE <<<"$VAD_FIELDS"
case "$VAD_FILE" in
    ""|*/*|*\\*) die "${VAD_MANIFEST}: \"file\" must be a plain file name" ;;
esac
VAD_PATH="${REPO_ROOT}/assets/models/${VAD_FILE}"
[ -f "$VAD_PATH" ] || die "bundled VAD missing: ${VAD_PATH}
       Fetch it with ./scripts/fetch-default-model.sh --manifest ${VAD_MANIFEST}"
[ "$(stat -f%z "$VAD_PATH")" = "$VAD_SIZE" ] || die "VAD size mismatch: expected ${VAD_SIZE}"
[ "$(fetch_sha "$VAD_PATH")" = "$VAD_SHA" ] || die "VAD sha256 mismatch: expected ${VAD_SHA}"
log "VAD verified (${VAD_FILE}, sha256 ${VAD_SHA:0:12}…)"

# --- Scribe runtime (llama-server), required for a release ------------------
if [ -z "$SCRIBE_RUNTIME_DIR" ] && [ "$WITHOUT_SCRIBE_RUNTIME" -eq 0 ]; then
    die "--scribe-runtime DIR is required (stage it with
       ./scripts/fetch-scribe-runtime.sh --platform macos-${ARCH}), or pass
       --without-scribe-runtime for a local smoke test only."
fi

# --- notices ---------------------------------------------------------------
NOTICES="${REPO_ROOT}/THIRD_PARTY_LICENSES.txt"
if [ ! -s "$NOTICES" ]; then
    if [ "$ALLOW_MISSING_NOTICES" -eq 1 ]; then
        warn "THIRD_PARTY_LICENSES.txt is missing; shipping without the generated notices (do not publish this build)"
    else
        die "THIRD_PARTY_LICENSES.txt is missing.
       Generate it with ./scripts/third-party-licenses.sh, or pass
       --allow-missing-notices for a local smoke test only."
    fi
fi

# --- credentials -----------------------------------------------------------
check_env() {
    local missing=""
    for var in CODESIGN_IDENTITY APPLE_ID APPLE_TEAM_ID APPLE_APP_PASSWORD; do
        if [ -z "${!var:-}" ]; then
            missing="${missing} ${var}"
        fi
    done
    if [ -n "$missing" ]; then
        die "missing required environment:${missing}
       These are CI secrets; they are never stored in the repository.
       Use --dry-run to assemble an unsigned build for inspection."
    fi
}

if [ "$DRY_RUN" -eq 0 ]; then
    check_env
fi

# --- assemble --------------------------------------------------------------
BUILD_DIR="${OUT_DIR}/build-${ARCH}"
APP_BUNDLE="${BUILD_DIR}/${APP_NAME}.app"
CONTENTS="${APP_BUNDLE}/Contents"
DMG_NAME="Munrel-Dictate-${VERSION}-${ARCH}.dmg"
DMG_PATH="${OUT_DIR}/${DMG_NAME}"

log "assembling ${APP_BUNDLE}"
rm -rf "$BUILD_DIR"
mkdir -p "${CONTENTS}/MacOS" "${CONTENTS}/Resources/models" "${CONTENTS}/Resources/fonts"

cp "$BINARY" "${CONTENTS}/MacOS/${EXECUTABLE}"
cp "$UPDATE_HELPER" "${CONTENTS}/MacOS/munrel-update-helper"
chmod +x "${CONTENTS}/MacOS/${EXECUTABLE}"
cp "$VAD_PATH" "${CONTENTS}/Resources/models/${VAD_FILE}"

cp LICENSE "${CONTENTS}/Resources/LICENSE"
cp LICENSE-MODELS.md "${CONTENTS}/Resources/LICENSE-MODELS.md"
cp COMMERCIAL.md "${CONTENTS}/Resources/COMMERCIAL.md"
# NOTICE carries the "Powered by Munrel" attribution (AGPL-3.0 section 7(b))
# and the upstream model attributions; About → "Licences tierces" opens this folder.
cp NOTICE "${CONTENTS}/Resources/NOTICE"
if [ -s "$NOTICES" ]; then
    cp "$NOTICES" "${CONTENTS}/Resources/THIRD_PARTY_LICENSES.txt"
fi

# Info.plist, with the two substituted literals verified first.
sed -e "s/__VERSION__/${VERSION}/g" -e "s/__BUILD__/${BUILD_NUMBER}/g" \
    packaging/macos/Info.plist > "${CONTENTS}/Info.plist"
if grep -q '__VERSION__\|__BUILD__' "${CONTENTS}/Info.plist"; then
    die "Info.plist still contains an unsubstituted placeholder"
fi
plutil -lint "${CONTENTS}/Info.plist" >/dev/null || die "Info.plist is not a valid plist"
printf 'APPL????' > "${CONTENTS}/PkgInfo"

# Icon: assets/munrel-dictate.icns, the one source of the app icon (the Munrel
# logo is a trademark, see NOTICE). packaging/windows/installer.ico and
# assets/munrel-dictate-256.png are generated from it.
ICON_SRC="${REPO_ROOT}/assets/munrel-dictate.icns"
if [ -f "$ICON_SRC" ]; then
    cp "$ICON_SRC" "${CONTENTS}/Resources/AppIcon.icns"
    log "icon:    ${ICON_SRC}"
else
    warn "no icon at ${ICON_SRC}; the bundle will use the generic app icon"
fi

# Fonts: each .ttf next to its OFL text where one exists.
shopt -s nullglob
FONT_COUNT=0
for font in assets/fonts/*.ttf; do
    cp "$font" "${CONTENTS}/Resources/fonts/"
    FONT_COUNT=$((FONT_COUNT + 1))
done
for ofl in assets/fonts/OFL-*.txt; do
    cp "$ofl" "${CONTENTS}/Resources/fonts/"
done
shopt -u nullglob
log "fonts:   ${FONT_COUNT} file(s)"

# Scribe runtime: Resources/scribe-runtime/llama-server is where the app looks
# (munrel_live::scribe::find_server).
if [ -n "$SCRIBE_RUNTIME_DIR" ]; then
    [ -d "$SCRIBE_RUNTIME_DIR" ] || die "--scribe-runtime is not a directory: ${SCRIBE_RUNTIME_DIR}"
    [ -f "${SCRIBE_RUNTIME_DIR}/llama-server" ] || die "no llama-server in ${SCRIBE_RUNTIME_DIR}"
    [ -f "${SCRIBE_RUNTIME_DIR}/LICENSE-llama.cpp.txt" ] || die "no LICENSE-llama.cpp.txt in ${SCRIBE_RUNTIME_DIR} (llama.cpp's MIT notice must ship)"
    [ -z "$(find "$SCRIBE_RUNTIME_DIR" -type l)" ] || die "${SCRIBE_RUNTIME_DIR} contains symlinks; stage it with fetch-scribe-runtime.sh"
    mkdir -p "${CONTENTS}/Resources/scribe-runtime"
    cp -R "${SCRIBE_RUNTIME_DIR}/." "${CONTENTS}/Resources/scribe-runtime/"
    chmod +x "${CONTENTS}/Resources/scribe-runtime/llama-server"
    log "runtime: scribe-runtime bundled ($(du -sh "${CONTENTS}/Resources/scribe-runtime" | awk '{print $1}'))"
else
    warn "no Scribe runtime (--without-scribe-runtime): Scribe cleanup unavailable; do not publish this build"
fi

# --- native runtime libraries ----------------------------------------------
# The macOS build links transcribe.cpp as a shared library (Metal backend) and
# the Silero gate brings ONNX Runtime. Both must be nested code in the bundle,
# and the binary must point at Frameworks with an rpath.
BINARY_DIR="$(cd "$(dirname "$BINARY")" && pwd)"
FRAMEWORKS="${CONTENTS}/Frameworks"
mkdir -p "$FRAMEWORKS"
LIB_COUNT=0
shopt -s nullglob
for lib in "$BINARY_DIR/transcribe-libs/"*.dylib "$BINARY_DIR"/libonnxruntime*.dylib "$BINARY_DIR"/libtranscribe*.dylib; do
    name="$(basename "$lib")"
    # A stable install name, so the loader resolves through the rpath.
    install_name_tool -id "@rpath/${name}" "$lib" 2>/dev/null || true
    cp "$lib" "${FRAMEWORKS}/${name}"
    LIB_COUNT=$((LIB_COUNT + 1))
done
shopt -u nullglob
if [ "$LIB_COUNT" -eq 0 ]; then
    die "no native runtime library found next to ${BINARY}
       expected ${BINARY_DIR}/transcribe-libs/*.dylib or libonnxruntime*.dylib.
       A release build must produce them (build.rs copies transcribe.cpp's
       shared runtime there; Cargo.toml depends on transcribe-cpp for it)."
fi
# The speech engine itself: without libtranscribe the app cannot start, even
# if other runtime libraries were found.
if ! compgen -G "${FRAMEWORKS}/libtranscribe*.dylib" >/dev/null; then
    die "libtranscribe*.dylib is missing from Contents/Frameworks
       (looked in ${BINARY_DIR}/transcribe-libs/ and next to the binary)."
fi
log "runtime libraries: ${LIB_COUNT} dylib(s) in Contents/Frameworks"

rewrite_build_paths() {
    local target="$1"
    otool -L "$target" 2>/dev/null | awk 'NR>1 {print $1}' | while IFS= read -r dep; do
        case "$dep" in
            /Users/*|/private/var/*|/tmp/*|/opt/*)
                install_name_tool -change "$dep" "@rpath/$(basename "$dep")" "$target" 2>/dev/null || true
                ;;
        esac
    done
}
rewrite_build_paths "${CONTENTS}/MacOS/${EXECUTABLE}"
for lib in "${FRAMEWORKS}"/*.dylib; do
    rewrite_build_paths "$lib"
done
if ! otool -l "${CONTENTS}/MacOS/${EXECUTABLE}" | grep -q "@executable_path/../Frameworks"; then
    install_name_tool -add_rpath "@executable_path/../Frameworks" "${CONTENTS}/MacOS/${EXECUTABLE}"
fi

log "bundle size: $(du -sh "$APP_BUNDLE" | awk '{print $1}')"

# --- sign ------------------------------------------------------------------
if [ "$DRY_RUN" -eq 1 ]; then
    log "[dry-run] skipping codesign, notarisation and stapling"
else
    log "signing"
    # Nested code first: hardened runtime requires inside-out signing.
    for lib in "${CONTENTS}/Frameworks"/*.dylib; do
        log "  signing $(basename "$lib")"
        codesign --force --options runtime --timestamp \
                 --sign "$CODESIGN_IDENTITY" "$lib"
    done
    if [ -d "${CONTENTS}/Resources/scribe-runtime" ]; then
        find "${CONTENTS}/Resources/scribe-runtime" -type f \
            \( -name '*.dylib' -o -name 'llama-server' \) -print0 \
        | while IFS= read -r -d '' nested; do
            log "  signing $(basename "$nested")"
            codesign --force --options runtime --timestamp \
                     --identifier "${BUNDLE_ID}.$(basename "$nested")" \
                     --sign "$CODESIGN_IDENTITY" "$nested"
        done
    fi

    log "  signing munrel-update-helper"
    codesign --force --options runtime --timestamp \
             --identifier "${BUNDLE_ID}.update-helper" \
             --sign "$CODESIGN_IDENTITY" "${CONTENTS}/MacOS/munrel-update-helper"

    codesign --force --deep --options runtime --timestamp \
             --entitlements packaging/macos/dictate.entitlements \
             --identifier "$BUNDLE_ID" \
             --sign "$CODESIGN_IDENTITY" "$APP_BUNDLE"

    log "verifying signature"
    codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"

    if [ "$SKIP_NOTARIZE" -eq 0 ]; then
        log "notarising the app"
        ZIP="${BUILD_DIR}/${APP_NAME}.zip"
        ditto -c -k --keepParent "$APP_BUNDLE" "$ZIP"
        xcrun notarytool submit "$ZIP" \
            --apple-id "$APPLE_ID" \
            --team-id "$APPLE_TEAM_ID" \
            --password "$APPLE_APP_PASSWORD" \
            --wait
        log "stapling the app"
        xcrun stapler staple "$APP_BUNDLE"
        xcrun stapler validate "$APP_BUNDLE"
    else
        warn "notarisation skipped (--skip-notarize); do not publish this DMG"
    fi
fi

# --- DMG -------------------------------------------------------------------
log "creating ${DMG_NAME}"
STAGE="${BUILD_DIR}/dmg"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp -R "$APP_BUNDLE" "$STAGE/"
ln -s /Applications "${STAGE}/Applications"

rm -f "$DMG_PATH"
if command -v create-dmg >/dev/null 2>&1; then
    create-dmg \
        --volname "$APP_NAME" \
        --window-pos 200 120 \
        --window-size 620 400 \
        --icon-size 128 \
        --icon "${APP_NAME}.app" 160 180 \
        --app-drop-link 460 180 \
        --no-internet-enable \
        "$DMG_PATH" "$STAGE" || die "create-dmg failed"
else
    log "create-dmg not installed; falling back to hdiutil"
    hdiutil create -volname "$APP_NAME" -srcfolder "$STAGE" -ov -format UDZO "$DMG_PATH" >/dev/null
fi

if [ "$DRY_RUN" -eq 0 ] && [ "$SKIP_NOTARIZE" -eq 0 ]; then
    log "notarising the DMG"
    xcrun notarytool submit "$DMG_PATH" \
        --apple-id "$APPLE_ID" \
        --team-id "$APPLE_TEAM_ID" \
        --password "$APPLE_APP_PASSWORD" \
        --wait
    xcrun stapler staple "$DMG_PATH"
    xcrun stapler validate "$DMG_PATH"
fi

DMG_SHA="$(fetch_sha "$DMG_PATH")"
log "dmg:     ${DMG_PATH}"
log "sha256:  ${DMG_SHA}"

if [ "$DRY_RUN" -eq 1 ]; then
    cat <<EOF

[dry-run] The .app and the DMG were assembled but NOT signed, NOT notarised,
          NOT stapled. They are for inspection only.

A real run would also have:
  codesign --force --deep --options runtime --timestamp \\
           --entitlements packaging/macos/dictate.entitlements \\
           --sign "\$CODESIGN_IDENTITY" "${APP_BUNDLE}"
  xcrun notarytool submit <zip> --wait  (then xcrun stapler staple)
  xcrun notarytool submit "${DMG_PATH}" --wait  (then staple)
EOF
fi

log "done"
