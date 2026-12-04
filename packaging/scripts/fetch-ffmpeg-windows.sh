#!/usr/bin/env bash
#
# fetch-ffmpeg-windows.sh - download and verify a pinned BtbN FFmpeg-Builds
# LGPL win64 static build, for bundling ffmpeg.exe / ffprobe.exe on Windows.
#
# Usage:
#   fetch-ffmpeg-windows.sh OUTDIR
#
# Pinned to a specific dated release tag (not `latest`) with a fixed asset name
# and a hard-coded sha256. It downloads into a fresh empty temp dir, verifies
# the hash, extracts into OUTDIR, prints the bin dir (containing ffmpeg.exe /
# ffprobe.exe), and copies the build's LICENSE into OUTDIR/licenses-ffmpeg for
# later attribution. It never executes the downloaded binaries.
#
# Credential-free: uses only the public release URL and a hard-coded checksum.
set -euo pipefail

outdir="${1:-}"

if [[ -z "$outdir" ]]; then
    echo "usage: fetch-ffmpeg-windows.sh OUTDIR" >&2
    exit 2
fi

fail() {
    echo "fetch-ffmpeg-windows.sh: $1" >&2
    exit 1
}

# Pinned build (BtbN/FFmpeg-Builds). Verified: the compiled-in configuration of
# ffmpeg.exe in this exact asset enables --enable-libopus and --enable-libvpx
# (libopus encode, libvpx-vp9 decode are required by the app), and it is the
# static -lgpl variant (self-contained ffmpeg.exe / ffprobe.exe, no DLL
# beside it). See packaging/README.md for the source of these facts.
release_tag="autobuild-2026-12-04-12-45"
asset="ffmpeg-n8.1.4-3-gdda796fddf-win64-lgpl-8.1.zip"
sha256sums="c4b0c8d8e1b90861be009c3596c9b6f14299ba4cf99c643e3198e5def5d4c1bb"

url="https://github.com/BtbN/FFmpeg-Builds/releases/download/${release_tag}/${asset}"

command -v curl >/dev/null 2>&1 || fail "curl not found on PATH"
command -v unzip >/dev/null 2>&1 || fail "unzip not found on PATH"
command -v sha256sum >/dev/null 2>&1 || fail "sha256sum not found on PATH"

# Download into a fresh empty temp dir.
tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/fuzzygram-ffmpeg.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT

echo "fetch-ffmpeg-windows.sh: downloading $url"
curl -fsSL --proto =https -o "$tmpdir/$asset" "$url"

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
