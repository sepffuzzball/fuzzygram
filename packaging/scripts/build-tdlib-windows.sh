#!/usr/bin/env bash
#
# build-tdlib-windows.sh - build the pinned TDLib `tdjson` shared library for
# Windows (MSVC x64). Runs inside Git Bash on windows-latest; cannot be run
# locally on Linux.
#
# Usage:
#   build-tdlib-windows.sh OUTDIR
#
# It uses vcpkg (at $VCPKG_INSTALLATION_ROOT, which GitHub Windows runners set)
# with the x64-windows-static triplet for OpenSSL/zlib/gperf, and forces a static
# MSVC runtime (MultiThreaded + CMP0091=NEW) so tdjson.dll is self-contained
# (no vcruntime import). The Visual Studio generator is resolved at runtime from
# whatever `vswhere` reports (no hardcoded VS year). It shallow-fetches the
# pinned commit, does a Release build of the `tdjson` target, and copies
# tdjson.dll and LICENSE_1_0.txt to OUTDIR. Credential-free: the only network is
# the git clone and vcpkg.
set -euo pipefail

# Pinned TDLib revision (see docs/tdlib-testing.md).
TDLIB_COMMIT="1b9efe84d6e9a2e2f6eadeeea32b0726d2b8c25d"

outdir="${1:-}"
if [[ -z "$outdir" ]]; then
    echo "usage: build-tdlib-windows.sh OUTDIR" >&2
    exit 2
fi

fail() {
    echo "build-tdlib-windows.sh: $1" >&2
    exit 1
}

command -v cmake >/dev/null 2>&1 || fail "cmake not found"
command -v git >/dev/null 2>&1 || fail "git not found"

vcpkg_root="${VCPKG_INSTALLATION_ROOT:-}"
[[ -n "$vcpkg_root" ]] || fail "VCPKG_INSTALLATION_ROOT is not set"
[[ -d "$vcpkg_root" ]] || fail "vcpkg root is not a directory: $vcpkg_root"
triplet="x64-windows-static"

# TDLib's native deps, statically linked. gperf is build-only but is installed
# through vcpkg too so the whole recipe uses one tool.
"$vcpkg_root/vcpkg.exe" install "openssl:$triplet" "zlib:$triplet" "gperf:$triplet"

# gperf.exe is a build-time tool that vcpkg installs but does not put on PATH.
# TDLib's CMake uses find_program(gperf), so add its directory to PATH.
gperf_bin="$(find "$vcpkg_root/installed/$triplet" -name gperf.exe -print -quit 2>/dev/null || true)"
[[ -n "$gperf_bin" ]] || fail "gperf.exe not found in the vcpkg install tree"
gperf_dir="$(dirname "$gperf_bin")"
export PATH="$gperf_dir:$PATH"

# --- shallow, exact-commit checkout --------------------------------------------
srcdir="$(mktemp -d "${TMPDIR:-$RUNNER_TEMP}/fuzzygram-tdlib-windows.XXXXXX")"
trap 'rm -rf "$srcdir"' EXIT

git init -q "$srcdir"
git -C "$srcdir" remote add origin https://github.com/tdlib/td.git
git -C "$srcdir" fetch --quiet --depth 1 origin "$TDLIB_COMMIT"
git -C "$srcdir" checkout --quiet FETCH_HEAD

# --- visual studio generator selection ------------------------------------------
# The runner image decides which Visual Studio is installed (windows-latest
# moved to VS 18 / 2026, dropping VS 17 / 2022), so never hardcode the
# generator: ask vswhere for the latest installed version and map its major
# version to the matching CMake Visual Studio generator name.
vswhere="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
[[ -x "$vswhere" ]] || fail "vswhere not found at $vswhere"
vs_major="$("$vswhere" -latest -products '*' \
    -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 \
    -property installationVersion 2>/dev/null | head -n1 | cut -d. -f1)"
case "$vs_major" in
    17) vs_generator="Visual Studio 17 2022" ;;
    18) vs_generator="Visual Studio 18 2026" ;;
    *)  fail "no CMake generator known for Visual Studio major version '$vs_major' (vswhere installationVersion); add a mapping to build-tdlib-windows.sh" ;;
esac
echo "build-tdlib-windows.sh: using generator '$vs_generator' (VS major $vs_major)"

# --- build ----------------------------------------------------------------------
builddir="$srcdir/build"
cmake -S "$srcdir" -B "$builddir" \
    -G "$vs_generator" -A x64 \
    -DCMAKE_TOOLCHAIN_FILE="$vcpkg_root/scripts/buildsystems/vcpkg.cmake" \
    -DVCPKG_TARGET_TRIPLET="$triplet" \
    -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded \
    -DCMAKE_POLICY_DEFAULT_CMP0091=NEW \
    -DCMAKE_BUILD_TYPE=Release
cmake --build "$builddir" --config Release --target tdjson -j 2

lib="$(find "$builddir" -name 'tdjson.dll' -print -quit)"
[[ -n "$lib" ]] || fail "tdjson.dll was not produced"

mkdir -p "$outdir"
if [[ -f "$srcdir/LICENSE_1_0.txt" ]]; then
    cp -f "$srcdir/LICENSE_1_0.txt" "$outdir/LICENSE_1_0.txt"
else
    fail "TDLib LICENSE_1_0.txt not found in the checkout"
fi
cp -f "$lib" "$outdir/tdjson.dll"

echo "build-tdlib-windows.sh: built $outdir/tdjson.dll (commit $TDLIB_COMMIT)"
echo "build-tdlib-windows.sh: wrote $outdir/LICENSE_1_0.txt"
