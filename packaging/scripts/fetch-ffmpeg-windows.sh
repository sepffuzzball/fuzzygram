#!/usr/bin/env bash
#
# fetch-ffmpeg-windows.sh - download and verify a pinned BtbN FFmpeg-Builds
# GPL win64 static build, for bundling ffmpeg.exe / ffprobe.exe on Windows.
#
# Usage:
#   fetch-ffmpeg-windows.sh OUTDIR
#   fetch-ffmpeg-windows.sh --print-pin [KEY]
#
# With --print-pin and no key, prints "<release_tag> <asset> <sha256>" on one
# line; with a key, prints one pinned value
# (release_tag|asset|sha256sums|url|mirror_url). Either way it exits after
# printing; callers (e.g. the release workflow's mirror job) read the pins
# from here instead of duplicating them.
#
# Pinned to a specific dated release tag (not `latest`) with a fixed asset name
# and a hard-coded sha256. It downloads into a fresh empty temp dir, verifies
# the hash, extracts into OUTDIR, prints the bin dir (containing ffmpeg.exe /
# ffprobe.exe), and copies the build's LICENSE into OUTDIR/licenses-ffmpeg for
# later attribution. It never executes the downloaded binaries.
#
# Credential-free: uses only the public release URLs and a hard-coded checksum.
# The BtbN release is tried first; if it is gone (BtbN prunes autobuild
# releases), it falls back to this repository's own mirror release, which the
# release workflow's mirror-ffmpeg job keeps populated.
set -euo pipefail

# Pinned build (BtbN/FFmpeg-Builds). Defined once here; both the --print-pin
# branch and the download path below read these.
release_tag="autobuild-2026-12-04-12-45"
asset="ffmpeg-n9.1-10-g918444b930-win64-gpl-9.1.zip"
# Verified: the compiled-in configuration of ffmpeg.exe in this exact asset
# enables --enable-gpl --enable-version3 --enable-libx264 --enable-libopus and
# --enable-libvpx (libx264 video-note encode, libopus encode and libvpx-vp9
# decode are required by the app), and it is the static -gpl variant
# (self-contained ffmpeg.exe / ffprobe.exe, no DLL beside it), licensed
# GPLv3-or-later (the bundled LICENSE.txt is the GPL v3 text; --enable-version3
# means "GPL v3 or later" per FFmpeg's configure). See packaging/README.md for
# the source of these facts.
sha256sums="f44eb79cd12cb432aace5e8a81f43924081cbbccd9931dec17ec132b36cf85da"

outdir="${1:-}"

if [[ "${1:-}" == "--print-pin" ]]; then
    key="${2:-}"
    case "$key" in
        release_tag) echo "$release_tag" ;;
        asset)       echo "$asset" ;;
        sha256sums)  echo "$sha256sums" ;;
        url)         echo "${FUZZYGRAM_FFMPEG_UPSTREAM_BASE:-https://github.com/BtbN/FFmpeg-Builds/releases/download}/${release_tag}/${asset}" ;;
        mirror_url)  echo "https://github.com/${FUZZYGRAM_FFMPEG_MIRROR_REPO:-sepffuzzball/fuzzygram}/releases/download/deps-ffmpeg/${asset}" ;;
        "")          echo "$release_tag $asset $sha256sums" ;;
        *)           echo "fetch-ffmpeg-windows.sh: unknown pin '$key' (release_tag|asset|sha256sums|url|mirror_url)" >&2; exit 2 ;;
    esac
    exit 0
fi

if [[ -z "$outdir" ]]; then
    echo "usage: fetch-ffmpeg-windows.sh OUTDIR" >&2
    exit 2
fi

fail() {
    echo "fetch-ffmpeg-windows.sh: $1" >&2
    exit 1
}

# Upstream base URL, overridable only for local testing of the mirror fallback.
btbn_base="${FUZZYGRAM_FFMPEG_UPSTREAM_BASE:-https://github.com/BtbN/FFmpeg-Builds/releases/download}"
btbn_url="${btbn_base%/}/${release_tag}/${asset}"
mirror_url="https://github.com/${FUZZYGRAM_FFMPEG_MIRROR_REPO:-sepffuzzball/fuzzygram}/releases/download/deps-ffmpeg/${asset}"

command -v curl >/dev/null 2>&1 || fail "curl not found on PATH"
command -v unzip >/dev/null 2>&1 || fail "unzip not found on PATH"
command -v sha256sum >/dev/null 2>&1 || fail "sha256sum not found on PATH"

# Download into a fresh empty temp dir.
tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/fuzzygram-ffmpeg.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT

downloaded_from=""
if curl -fsSL --proto =https -o "$tmpdir/$asset" "$btbn_url"; then
    downloaded_from="$btbn_url"
else
    echo "fetch-ffmpeg-windows.sh: BtbN download failed; falling back to the repo mirror" >&2
    curl -fsSL --proto =https -o "$tmpdir/$asset" "$mirror_url" \
        || fail "could not download $asset from BtbN ($btbn_url) or the mirror ($mirror_url)"
    downloaded_from="$mirror_url"
fi
echo "fetch-ffmpeg-windows.sh: downloaded from $downloaded_from"

actual="$(sha256sum "$tmpdir/$asset" | awk '{print $1}')"
echo "fetch-ffmpeg-windows.sh: sha256 $actual"
if [[ "$actual" != "$sha256sums" ]]; then
    fail "sha256 mismatch for $asset (expected $sha256sums, got $actual)"
fi

# Extract into OUTDIR.
mkdir -p "$outdir"
unzip -q "$tmpdir/$asset" -d "$outdir"

# Locate the bin dir holding ffmpeg.exe / ffprobe.exe.
bin_dir="$(find "$outdir" -type d -name bin -print -quit)"
if [[ -z "$bin_dir" ]]; then
    fail "no bin dir found after extracting into $outdir"
fi
if [[ ! -f "$bin_dir/ffmpeg.exe" || ! -f "$bin_dir/ffprobe.exe" ]]; then
    fail "ffmpeg.exe/ffprobe.exe not found in bin dir: $bin_dir"
fi

# Get some files instead of a raw library path to point at for notices.
licenses_dir="$outdir/licenses-ffmpeg"
mkdir -p "$licenses_dir"
# The extracted root has LICENSE.txt (and only a LICENSE.txt, no README).
license_file="$(find "$outdir" -type f -iname 'LICENSE*' -print -quit)"
if [[ -z "$license_file" ]]; then
    fail "no LICENSE file found after extracting into $outdir"
fi
cp "$license_file" "$licenses_dir/LICENSE.txt"

echo "fetch-ffmpeg-windows.sh: bin dir: $bin_dir"
echo "fetch-ffmpeg-windows.sh: extracted into $outdir"
echo "fetch-ffmpeg-windows.sh: notice written to $licenses_dir/LICENSE.txt"
