#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Fetch the Scribe runtime: the official llama.cpp `llama-server` release,
# pinned by tag, asset, size and SHA-256 (below), and stage it for the package
# scripts. Scribe (the text cleanup) runs on it; the release ships it.
#
# Fail-closed: an unknown platform, a download error, a size or SHA-256
# mismatch, an archive without `llama-server`, its GPU backend or its LICENSE
# stops the script with a non-zero exit, and nothing is staged.
#
# The pins are the official ggml-org assets of release b11617 (the build Scribe
# is tested on). Update tag, asset names, sizes and digests together;
# the digests are those GitHub publishes for each release asset.
#
# Usage:
#   ./scripts/fetch-scribe-runtime.sh --platform macos-arm64 \
#       --stage-dir build/scribe-runtime-macos-arm64
#   ./scripts/fetch-scribe-runtime.sh --platform windows-x64 --dry-run
#   ./scripts/fetch-scribe-runtime.sh --platform macos-x64 --archive FILE   # no download
#
# Result: STAGE_DIR/llama-server[.exe] + the libraries it loads (flat, no
# symlinks on macOS) + LICENSE-llama.cpp.txt + .runtime.json (the pin).
# package-macos.sh / package-windows.ps1 take STAGE_DIR as --scribe-runtime.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

RELEASE_TAG="b11617"
BASE_URL="https://github.com/ggml-org/llama.cpp/releases/download/${RELEASE_TAG}"

PLATFORM=""
STAGE_DIR=""
ARCHIVE=""
DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: fetch-scribe-runtime.sh --platform macos-arm64|macos-x64|windows-x64 [options]

  --platform P     Target platform (required).
  --stage-dir DIR  Where to stage the runtime (default: build/scribe-runtime-P).
                   Replaced as a whole on success, untouched on failure.
  --archive FILE   Verify and stage this already-downloaded asset instead of
                   downloading it (it must match the pin like a download).
  --dry-run        Print the pin and the plan as JSON, change nothing.
  -h, --help       Show this help.
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --platform)  shift; [ "$#" -gt 0 ] || { echo "error: --platform needs a value" >&2; exit 2; }; PLATFORM="$1" ;;
        --stage-dir) shift; [ "$#" -gt 0 ] || { echo "error: --stage-dir needs a value" >&2; exit 2; }; STAGE_DIR="$1" ;;
        --archive)   shift; [ "$#" -gt 0 ] || { echo "error: --archive needs a value" >&2; exit 2; }; ARCHIVE="$1" ;;
        --dry-run)   DRY_RUN=1 ;;
        -h|--help)   usage; exit 0 ;;
        *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

die() { echo "error: $*" >&2; exit 1; }
log() { echo "==> $*"; }

# --- the pins ---------------------------------------------------------------
case "$PLATFORM" in
    macos-arm64)
        ASSET="llama-${RELEASE_TAG}-bin-macos-arm64.tar.gz"
        ASSET_SIZE=12157609
        ASSET_SHA256="051bb0b55b3e5e72081aa819131ba30c74d910acc915b28bab298757472e39d9"
        BINARY="llama-server"
        GPU_BACKEND="libggml-metal.0.dylib"
        ;;
    macos-x64)
        ASSET="llama-${RELEASE_TAG}-bin-macos-x64.tar.gz"
        ASSET_SIZE=11650509
        ASSET_SHA256="1fb8882f87ba0a037b835067cd067c485fb65b460eaf8920017959e537cd168a"
        BINARY="llama-server"
        GPU_BACKEND="libggml-metal.0.dylib"
        ;;
    windows-x64)
        # Vulkan build: the same GPU path as the speech engine on Windows.
        ASSET="llama-${RELEASE_TAG}-bin-win-vulkan-x64.zip"
        ASSET_SIZE=32183619
        ASSET_SHA256="540649b52663e8c9c94613288824dc4c96dfb7b226d2ec2507dfd1279dc4c60c"
        BINARY="llama-server.exe"
        GPU_BACKEND="ggml-vulkan*.dll"
        ;;
    "") echo "error: --platform is required" >&2; usage >&2; exit 2 ;;
    *) echo "error: unknown platform: ${PLATFORM} (macos-arm64, macos-x64, windows-x64)" >&2; exit 2 ;;
esac
ASSET_URL="${BASE_URL}/${ASSET}"

if [ -z "$STAGE_DIR" ]; then
    STAGE_DIR="${REPO_ROOT}/build/scribe-runtime-${PLATFORM}"
fi

if [ "$DRY_RUN" -eq 1 ]; then
    cat <<EOF
{
  "release": "${RELEASE_TAG}",
  "platform": "${PLATFORM}",
  "asset": "${ASSET}",
  "url": "${ASSET_URL}",
  "size_bytes": ${ASSET_SIZE},
  "sha256": "${ASSET_SHA256}",
  "binary": "${BINARY}",
  "stage_dir": "${STAGE_DIR}"
}
EOF
    exit 0
fi

# --- helpers ----------------------------------------------------------------
file_size() {
    if stat -f%z "$1" >/dev/null 2>&1; then stat -f%z "$1"; else stat -c%s "$1"; fi
}
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "no sha256sum and no shasum: cannot verify the runtime"
    fi
}

WORK="$(mktemp -d "${TMPDIR:-/tmp}/scribe-runtime.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT INT TERM
DOWNLOADED="${WORK}/${ASSET}"
EXTRACTED="${WORK}/extract"
STAGED="${WORK}/staged"
mkdir -p "$EXTRACTED" "$STAGED"

# --- obtain and verify ------------------------------------------------------
if [ -n "$ARCHIVE" ]; then
    [ -f "$ARCHIVE" ] || die "--archive is not a file: ${ARCHIVE}"
    cp "$ARCHIVE" "$DOWNLOADED"
    log "archive: ${ARCHIVE}"
else
    command -v curl >/dev/null 2>&1 || die "curl is required"
    log "downloading ${ASSET_URL}"
    curl --fail --location --retry 3 --retry-delay 2 --proto '=https' --tlsv1.2 \
         --output "$DOWNLOADED" "$ASSET_URL" || die "download failed: ${ASSET_URL}"
fi

actual_size="$(file_size "$DOWNLOADED")"
[ "$actual_size" = "$ASSET_SIZE" ] || die "size mismatch for ${ASSET}: expected ${ASSET_SIZE}, got ${actual_size}; nothing staged"
actual_sha="$(sha256_of "$DOWNLOADED")"
[ "$actual_sha" = "$ASSET_SHA256" ] || die "SHA-256 mismatch for ${ASSET}: expected ${ASSET_SHA256}, got ${actual_sha}; nothing staged"
log "verified ${ASSET} (${ASSET_SIZE} bytes, sha256 ${ASSET_SHA256:0:12}…)"

# --- extract ----------------------------------------------------------------
case "$ASSET" in
    *.tar.gz) tar -xzf "$DOWNLOADED" -C "$EXTRACTED" ;;
    *.zip)
        # Git Bash does not always have unzip; Windows' own bsdtar reads zip.
        # By full path: Git's GNU tar, first on PATH there, does not.
        windows_tar="${SYSTEMROOT:-}/System32/tar.exe"
        if command -v unzip >/dev/null 2>&1; then
            unzip -q "$DOWNLOADED" -d "$EXTRACTED"
        elif [ -n "${SYSTEMROOT:-}" ] && [ -x "$windows_tar" ]; then
            "$windows_tar" -xf "$DOWNLOADED" -C "$EXTRACTED"
        else
            die "unzip or Windows tar.exe is required for ${ASSET}"
        fi
        ;;
esac

server="$(find "$EXTRACTED" -type f -name "$BINARY" | head -n 1)"
[ -n "$server" ] || die "the official archive has no ${BINARY}"
bundle_root="$(dirname "$server")"
licence="$(find "$EXTRACTED" -type f -name LICENSE | head -n 1)"
# The Windows archives carry no LICENSE: the notice of the pinned tag, kept in
# the repository (packaging/licenses, from llama.cpp at RELEASE_TAG), ships instead.
if [ -z "$licence" ] && [ -f "${REPO_ROOT}/packaging/licenses/llama.cpp-LICENSE.txt" ]; then
    licence="${REPO_ROOT}/packaging/licenses/llama.cpp-LICENSE.txt"
fi
[ -n "$licence" ] || die "the official archive has no LICENSE (llama.cpp is MIT; its notice must ship)"

# --- stage ------------------------------------------------------------------
case "$PLATFORM" in
    macos-*)
        [ "$(uname -s)" = "Darwin" ] || die "staging a macOS runtime needs macOS (otool)"
        # llama-server loads its dylibs through @rpath by their SYMLINK names;
        # a signed .app cannot carry symlinks, so copy the @rpath closure flat,
        # each file under the name the loader asks for.
        rpath_deps() { otool -L "$1" | awk '/@rpath\//{sub("@rpath/", "", $1); print $1}'; }
        cp "$server" "${STAGED}/${BINARY}"
        queue=("${STAGED}/${BINARY}")
        while [ "${#queue[@]}" -gt 0 ]; do
            current="${queue[0]}"; queue=("${queue[@]:1}")
            for dep in $(rpath_deps "$current"); do
                [ -f "${STAGED}/${dep}" ] && continue
                [ -e "${bundle_root}/${dep}" ] || die "the archive lacks ${dep}, needed by $(basename "$current")"
                cp -L "${bundle_root}/${dep}" "${STAGED}/${dep}"
                queue+=("${STAGED}/${dep}")
            done
        done
        [ -z "$(find "$STAGED" -type l)" ] || die "the staged runtime still contains symlinks"
        chmod 755 "${STAGED}/${BINARY}" "${STAGED}"/*.dylib
        xattr -cr "$STAGED" 2>/dev/null || true
        # Ad-hoc signature for development runs (the upstream files are only
        # linker-signed); package-macos.sh re-signs everything with the
        # Developer ID and the hardened runtime.
        find "$STAGED" -type f \( -name "$BINARY" -o -name '*.dylib' \) -exec codesign --force --sign - {} + \
            || die "ad-hoc signing of the staged runtime failed"
        ;;
    windows-*)
        # The zip is flat: the server and every DLL it loads side by side.
        cp -R "${bundle_root}/." "$STAGED/"
        ;;
esac
compgen -G "${STAGED}/${GPU_BACKEND}" >/dev/null || die "the archive has no GPU backend ${GPU_BACKEND}"
cp "$licence" "${STAGED}/LICENSE-llama.cpp.txt"

cat > "${STAGED}/.runtime.json" <<EOF
{
  "release": "${RELEASE_TAG}",
  "platform": "${PLATFORM}",
  "asset": "${ASSET}",
  "sha256": "${ASSET_SHA256}",
  "source": "${ASSET_URL}"
}
EOF

# Replace the stage directory only now that everything is in place.
mkdir -p "$(dirname "$STAGE_DIR")"
rm -rf "$STAGE_DIR"
mv "$STAGED" "$STAGE_DIR"
log "staged llama.cpp ${RELEASE_TAG} (${PLATFORM}) in ${STAGE_DIR}"
