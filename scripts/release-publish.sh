#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Publish step of a Munrel Dictate release: the release workflow's last job.
# It runs there because it signs the update channel with its secret key,
# which only GitHub holds.
#
# It works on the GitHub release v<version> as it stands:
#
#   1. none yet: created as a draft, its tag to be made at --target (the
#      commit built); a draft has its target moved to --target;
#   2. --built DIR: those files replace the release's files of the same name
#      (the platforms just rebuilt); the other platform's files stay;
#   3. latest.json (one signed entry per platform present) and SHA256SUMS
#      are rewritten from every installable file the release now carries;
#   4. a draft goes public once it carries every platform of --platforms;
#      until then it waits (a local « both » release waits for the second
#      machine). An unsigned macOS build never goes out, and never replaces
#      the files of a published release.
#
# A published release is updated in place: same version, the rebuilt
# platform's files replaced, latest.json re-signed. Installed apps of that
# version are not offered the rebuild (same number); a new version is.
#
# Usage (GH_TOKEN, GITHUB_REPOSITORY, MUNREL_DICTATE_UPDATE_SIGNING_KEY set;
# needs gh, jq, minisign):
#   scripts/release-publish.sh --version 0.2.4 --platforms both --target <sha> \
#       [--built DIR] [--unsigned-macos]
set -euo pipefail

VERSION=""
PLATFORMS=""
TARGET=""
BUILT=""
UNSIGNED_MACOS=0

die() { echo "::error::$*" >&2; exit 1; }
log() { echo "==> $*"; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version) shift; VERSION="${1:-}" ;;
        --platforms) shift; PLATFORMS="${1:-}" ;;
        --target) shift; TARGET="${1:-}" ;;
        --built) shift; BUILT="${1:-}" ;;
        --unsigned-macos) UNSIGNED_MACOS=1 ;;
        -h|--help) sed -n '3,28p' "$0"; exit 0 ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done

[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--version X.Y.Z required"
case "$PLATFORMS" in both|macos|windows) ;; *) die "--platforms both|macos|windows" ;; esac
[ -n "$TARGET" ] || die "--target <commit> required"
REPO="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}"
[ -n "${MUNREL_DICTATE_UPDATE_SIGNING_KEY:-}" ] \
    || die "MUNREL_DICTATE_UPDATE_SIGNING_KEY absent: no latest.json, installed apps would never see this release"
for tool in gh jq minisign; do command -v "$tool" >/dev/null || die "$tool missing"; done

TAG="v${VERSION}"
DMG="Munrel-Dictate-${VERSION}-arm64.dmg"
MAC_UPDATE="Munrel-Dictate-${VERSION}-arm64.app.tar.gz"
WIN="Munrel-Dictate-${VERSION}-setup.exe"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Extract release notes for $VERSION from CHANGELOG.md if present.
NOTES_FILE="${WORK}/release-notes.md"
if [ -f "CHANGELOG.md" ]; then
    awk -v ver="$VERSION" '
        /^##[[:space:]]+/ {
            if (in_sec) exit
            line = $0
            sub(/^##[[:space:]]+\[?/, "", line)
            sub(/\].*$/, "", line)
            sub(/[[:space:]].*$/, "", line)
            if (line == ver) { in_sec = 1; next }
        }
        in_sec { print }
    ' CHANGELOG.md | sed -e '/./,$!d' > "$NOTES_FILE"
fi
RELEASE_NOTES="Munrel Dictate ${VERSION}"
if [ -s "$NOTES_FILE" ]; then
    RELEASE_NOTES="$(cat "$NOTES_FILE")"
fi

state="$(gh release view "$TAG" -R "$REPO" --json isDraft \
    --jq 'if .isDraft then "draft" else "published" end' 2>/dev/null || echo none)"
log "release ${TAG}: ${state}"

if [ "$UNSIGNED_MACOS" = 1 ] && [ "$state" = published ]; then
    die "unsigned macOS build: it does not replace the files of a published release"
fi

# --- 1. The release -----------------------------------------------------------
case "$state" in
    none)
        if [ -s "$NOTES_FILE" ]; then
            gh release create "$TAG" -R "$REPO" --draft --target "$TARGET" \
                --title "Munrel Dictate ${VERSION}" --notes-file "$NOTES_FILE" >/dev/null
        else
            gh release create "$TAG" -R "$REPO" --draft --target "$TARGET" \
                --title "Munrel Dictate ${VERSION}" --generate-notes >/dev/null
        fi
        state=draft
        log "created ${TAG} (draft, at ${TARGET:0:12})"
        ;;
    draft)
        if [ -s "$NOTES_FILE" ]; then
            gh release edit "$TAG" -R "$REPO" --target "$TARGET" --notes-file "$NOTES_FILE" >/dev/null
        else
            gh release edit "$TAG" -R "$REPO" --target "$TARGET" >/dev/null
        fi
        ;;
esac

# --- 2. The files just built --------------------------------------------------
if [ -n "$BUILT" ]; then
    shopt -s nullglob
    files=("$BUILT"/*)
    shopt -u nullglob
    [ "${#files[@]}" -gt 0 ] || die "nothing built in ${BUILT}"
    for file in "${files[@]}"; do
        case "$(basename "$file")" in
            "$DMG"|"$MAC_UPDATE"|"$WIN") ;;
            *) die "unexpected file: $(basename "$file")" ;;
        esac
    done
    gh release upload "$TAG" -R "$REPO" --clobber "${files[@]}"
    log "uploaded: $(cd "$BUILT" && echo *)"
fi

# --- 3. latest.json and SHA256SUMS from what the release carries ---------------
gh release download "$TAG" -R "$REPO" -D "$WORK" -p "$DMG" -p "$MAC_UPDATE" -p "$WIN" 2>/dev/null || true
has_macos=0
has_windows=0
if [ -f "${WORK}/${DMG}" ] && [ -f "${WORK}/${MAC_UPDATE}" ]; then has_macos=1; fi
if [ -f "${WORK}/${WIN}" ]; then has_windows=1; fi
[ "$has_macos" = 1 ] || [ "$has_windows" = 1 ] || die "${TAG} carries no installable file"

key="${WORK}/update.key"
printf '%s\n' "$MUNREL_DICTATE_UPDATE_SIGNING_KEY" > "$key"
chmod 600 "$key"
base="https://github.com/${REPO}/releases/download/${TAG}"
entry() {
    # entry <platform> <file>: sign <file>, print its manifest entry.
    minisign -S -s "$key" -m "${WORK}/$2" -x "${WORK}/$2.sig" -t "file:$2 version:${VERSION}" >/dev/null
    jq -n --arg platform "$1" --arg url "${base}/$2" --arg sig "$(base64 -w0 "${WORK}/$2.sig")" \
        '{($platform): {url: $url, signature: $sig}}'
}
{
    if [ "$has_macos" = 1 ]; then entry darwin-aarch64 "$MAC_UPDATE"; fi
    if [ "$has_windows" = 1 ]; then entry windows-x86_64 "$WIN"; fi
} | jq -s --arg version "$VERSION" --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
        --arg notes "$RELEASE_NOTES" \
        '{version: $version, pub_date: $date, notes: $notes, platforms: add}' > "${WORK}/latest.json"
rm -f "$key" "${WORK}"/*.sig
cat "${WORK}/latest.json"

sums=()
if [ "$has_macos" = 1 ]; then sums+=("$DMG" "$MAC_UPDATE"); fi
if [ "$has_windows" = 1 ]; then sums+=("$WIN"); fi
( cd "$WORK" && sha256sum "${sums[@]}" ) > "${WORK}/SHA256SUMS"
cat "${WORK}/SHA256SUMS"
gh release upload "$TAG" -R "$REPO" --clobber "${WORK}/latest.json" "${WORK}/SHA256SUMS"

# --- 4. Public or not yet ------------------------------------------------------
missing=()
case "$PLATFORMS" in both|macos) [ "$has_macos" = 1 ] || missing+=(macOS) ;; esac
case "$PLATFORMS" in both|windows) [ "$has_windows" = 1 ] || missing+=(Windows) ;; esac

if [ "$state" = published ]; then
    log "${TAG} updated in place (it was already published)"
elif [ "${#missing[@]}" -gt 0 ]; then
    echo "::notice::${TAG} stays a draft: waiting for ${missing[*]}"
elif [ "$UNSIGNED_MACOS" = 1 ]; then
    echo "::error::Unsigned macOS build: ${TAG} stays a DRAFT and must not be published."
else
    # « Latest » only when no published release has a higher version (an
    # older version updated in place does not take the badge).
    newest="$( { gh release list -R "$REPO" --exclude-drafts --limit 200 --json tagName --jq '.[].tagName' \
        | sed 's/^v//' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' || true; echo "$VERSION"; } | sort -V | tail -n1)"
    latest=false
    if [ "$newest" = "$VERSION" ]; then latest=true; fi
    gh release edit "$TAG" -R "$REPO" --draft=false --latest="$latest" >/dev/null
    log "${TAG} published (latest: ${latest})"
fi
