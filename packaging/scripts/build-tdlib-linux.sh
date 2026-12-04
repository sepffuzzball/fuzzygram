#!/usr/bin/env bash
#
# build-tdlib-linux.sh - build the pinned TDLib `tdjson` shared library for
# Linux. Intended to run inside a Debian/Ubuntu container (the job that calls
# it uses debian:bookworm) or on an Arch container.
#
# Usage:
#   build-tdlib-linux.sh OUTDIR
#
# It installs the native build deps (idempotent), shallow-fetches the pinned
# commit, does a Release build of the `tdjson` target with -j 2, copies the
# REAL shared library (following any symlink) to OUTDIR/libtdjson.so and the
# Boost license to OUTDIR/LICENSE_1_0.txt, then verifies the `td_execute` symbol
# is exported and prints `ldd`. Credential-free: the only network is the git
# clone from GitHub.
set -euo pipefail

# Pinned TDLib revision (see docs/tdlib-testing.md).
TDLIB_COMMIT="1b9efe84d6e9a2e2f6eadeeea32b0726d2b8c25d"

outdir="${1:-}"
if [[ -z "$outdir" ]]; then
    echo "usage: build-tdlib-linux.sh OUTDIR" >&2
    exit 2
fi

fail() {
    echo "build-tdlib-linux.sh: $1" >&2
    exit 1
}

# --- native build deps (only run through the package manager that exists) ----
if command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq >/dev/null
    apt-get install -y -qq --no-install-recommends \
        build-essential git cmake gperf php-cli zlib1g-dev libssl-dev
elif command -v pacman >/dev/null 2>&1; then
    pacman -Syu --noconfirm --needed \
        base-devel git cmake gperf php zlib openssl >/dev/null
else
    fail "no known package manager (apt-get/pacman)"
fi

command -v git >/dev/null 2>&1 || fail "git not found"
command -v cmake >/dev/null 2>&1 || fail "cmake not found"
command -v gperf >/dev/null 2>&1 || fail "gperf not found"

# --- shallow, exact-commit checkout --------------------------------------------
srcdir="$(mktemp -d "${TMPDIR:-/tmp}/fuzzygram-tdlib.XXXXXX")"
trap 'rm -rf "$srcdir"' EXIT

git init -q "$srcdir"
git -C "$srcdir" remote add origin https://github.com/tdlib/td.git
git -C "$srcdir" fetch --quiet --depth 1 origin "$TDLIB_COMMIT"
git -C "$srcdir" checkout --quiet FETCH_HEAD

# --- build ----------------------------------------------------------------------
builddir="$srcdir/build"
cmake -S "$srcdir" -B "$builddir" -DCMAKE_BUILD_TYPE=Release
cmake --build "$builddir" --target tdjson -j 2

lib="$(find "$builddir" -name 'libtdjson.so' -print -quit)"
[[ -n "$lib" ]] || fail "libtdjson.so was not produced"

mkdir -p "$outdir"
if [[ -f "$srcdir/LICENSE_1_0.txt" ]]; then
    cp -f "$srcdir/LICENSE_1_0.txt" "$outdir/LICENSE_1_0.txt"
else
    fail "TDLib LICENSE_1_0.txt not found in the checkout"
fi

# Copy the real file (resolve any symlink into a regular file).
cp -L "$lib" "$outdir/libtdjson.so"

if ! nm -D "$outdir/libtdjson.so" 2>/dev/null | grep -q ' td_execute'; then
    fail "td_execute symbol is missing from $outdir/libtdjson.so"
fi

echo "build-tdlib-linux.sh: built $outdir/libtdjson.so (commit $TDLIB_COMMIT)"
echo "build-tdlib-linux.sh: ldd:"
ldd "$outdir/libtdjson.so" || true
echo "build-tdlib-linux.sh: td_execute symbol present"
echo "build-tdlib-linux.sh: wrote $outdir/LICENSE_1_0.txt"
