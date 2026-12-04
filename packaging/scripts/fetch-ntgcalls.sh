#!/usr/bin/env bash
#
# fetch-ntgcalls.sh - download and verify the pinned NTgCalls v3.0.7 shared lib.
#
# Usage:
#   fetch-ntgcalls.sh linux|windows OUTDIR
#
# It downloads the matching asset into a fresh empty temp dir, verifies its
# pinned sha256, unzips it into OUTDIR, and prints the path of the shared lib
# it found (libntgcalls.so for linux, ntgcalls.dll for windows). It fails on a
# hash mismatch and never executes anything downloaded.
#
# Credential-free: uses only the public release URL and a hard-coded checksum.
set -euo pipefail

platform="${1:-}"
outdir="${2:-}"

if [[ -z "$platform" || -z "$outdir" ]]; then
    echo "usage: fetch-ntgcalls.sh linux|windows OUTDIR" >&2
    exit 2
fi

fail() {
    echo "fetch-ntgcalls.sh: $1" >&2
    exit 1
}

release_tag="v3.0.7"

case "$platform" in
    linux)
        asset="ntgcalls.linux-x86_64-shared_libs.zip"
        sha256sums="817bf6e070d96117ed3d9e96f61be1f922e699104ed9ab47a59e3b22dc1d2d6a"
        lib_name="libntgcalls.so"
        ;;
    windows)
        asset="ntgcalls.windows-x86_64-shared_libs.zip"
        sha256sums="6141e736ba7fa718917b411893209d9266f11b26d0fb6560d3720d25264b48d4"
        lib_name="ntgcalls.dll"
        ;;
    *)
        fail "unknown platform '$platform' (expected linux or windows)"
        ;;
esac

url="https://github.com/pytgcalls/ntgcalls/releases/download/${release_tag}/${asset}"

command -v curl >/dev/null 2>&1 || fail "curl not found on PATH"
command -v unzip >/dev/null 2>&1 || fail "unzip not found on PATH"
command -v sha256sum >/dev/null 2>&1 || fail "sha256sum not found on PATH"

# Download into a fresh empty temp dir (nothing executed from it).
tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/fuzzygram-ntgcalls.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT

echo "fetch-ntgcalls.sh: downloading $url"
curl -fsSL --proto =https -o "$tmpdir/$asset" "$url"

actual="$(sha256sum "$tmpdir/$asset" | awk '{print $1}')"
echo "fetch-ntgcalls.sh: sha256 $actual"
if [[ "$actual" != "$sha256sums" ]]; then
    fail "sha256 mismatch for $asset (expected $sha256sums, got $actual)"
fi

# Unzip into OUTDIR.
mkdir -p "$outdir"
unzip -q "$tmpdir/$asset" -d "$outdir"

# Locate the shared library.
lib_path="$(find "$outdir" -name "$lib_name" -print -quit)"
if [[ -z "$lib_path" ]]; then
    fail "no shared library '$lib_name' found after extracting into $outdir"
fi

# The archive carries its own notices; carry them alongside the library.
echo "fetch-ntgcalls.sh: extracted shared library: $lib_path"
echo "fetch-ntgcalls.sh: extracted into $outdir"
