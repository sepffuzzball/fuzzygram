#!/usr/bin/env bash
#
# stage-windows.sh - assemble a Windows stage dir from prebuilt inputs.
# Runs in Git Bash on windows-latest.
#
# Usage:
#   stage-windows.sh --exe PATH --tdjson-dir DIR --ntgcalls-dir DIR \
#                    --ffmpeg-dir DIR --icons DIR --licenses DIR --out DIR
#
# Output layout (all under OUT):
#   fuzzygram.exe
#   tdjson.dll                  (+ every other *.dll from --tdjson-dir)
#   ntgcalls.dll                (+ every other *.dll from --ntgcalls-dir)
#   ffmpeg.exe, ffprobe.exe     (+ any *.dll in --ffmpeg-dir/bin)
#   fuzzygram.ico
#   licenses/                   (every file from --licenses)
#
# Credential-free: it only copies, never downloads or executes.
set -euo pipefail

exe=""
tdjson_dir=""
ntgcalls_dir=""
ffmpeg_dir=""
icons=""
licenses=""
out=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --exe)         exe="$2";         shift 2 ;;
        --tdjson-dir)  tdjson_dir="$2";  shift 2 ;;
        --ntgcalls-dir) ntgcalls_dir="$2"; shift 2 ;;
        --ffmpeg-dir)  ffmpeg_dir="$2";  shift 2 ;;
        --icons)       icons="$2";       shift 2 ;;
        --licenses)    licenses="$2";    shift 2 ;;
        --out)         out="$2";         shift 2 ;;
        *)
            echo "stage-windows.sh: unknown argument: $1" >&2
            echo "usage: stage-windows.sh --exe PATH --tdjson-dir DIR --ntgcalls-dir DIR --ffmpeg-dir DIR --icons DIR --licenses DIR --out DIR" >&2
            exit 2
            ;;
    esac
done

fail() {
    echo "stage-windows.sh: $1" >&2
    exit 1
}

[[ -n "$exe" ]]          || fail "missing required argument: --exe PATH"
[[ -n "$tdjson_dir" ]]   || fail "missing required argument: --tdjson-dir DIR"
[[ -n "$ntgcalls_dir" ]] || fail "missing required argument: --ntgcalls-dir DIR"
[[ -n "$ffmpeg_dir" ]]   || fail "missing required argument: --ffmpeg-dir DIR"
[[ -n "$icons" ]]        || fail "missing required argument: --icons DIR"
[[ -n "$licenses" ]]     || fail "missing required argument: --licenses DIR"
[[ -n "$out" ]]          || fail "missing required argument: --out DIR"

[[ -f "$exe" ]] || fail "--exe is not a regular file: $exe"
[[ -d "$tdjson_dir" ]]   || fail "--tdjson-dir is not a directory: $tdjson_dir"
[[ -d "$ntgcalls_dir" ]] || fail "--ntgcalls-dir is not a directory: $ntgcalls_dir"
[[ -d "$ffmpeg_dir" ]]   || fail "--ffmpeg-dir is not a directory: $ffmpeg_dir"
[[ -d "$icons" ]]        || fail "--icons is not a directory: $icons"
[[ -d "$licenses" ]]     || fail "--licenses is not a directory: $licenses"

if [[ -d "$out" ]] && [[ -n "$(find "$out" -mindepth 1 -print -quit)" ]]; then
    fail "--out directory is not empty: $out"
fi
mkdir -p "$out"

# --- required assets ----------------------------------------------------------
[[ -f "$exe" ]] || fail "--exe missing: $exe"

# tdjson.dll sits at the top of the TDLib OUTDIR (build-tdlib-windows.sh copies
# it next to LICENSE_1_0.txt).
[[ -f "$tdjson_dir/tdjson.dll" ]] || fail "tdjson.dll not found in --tdjson-dir: $tdjson_dir"
[[ -f "$icons/fuzzygram.ico" ]] || fail "fuzzygram.ico not found in --icons: $icons"

# The NTgCalls archive extracts into a lib/ subdir (ntg/lib/ntgcalls.dll), so
# locate the DLL anywhere under --ntgcalls-dir instead of assuming the top
# level, and refuse ambiguous inputs.
ntgcalls_dll="$(find "$ntgcalls_dir" -type f -name ntgcalls.dll -print -quit)"
ntgcalls_count="$(find "$ntgcalls_dir" -type f -name ntgcalls.dll | wc -l)"
if [[ -z "$ntgcalls_dll" ]]; then
    fail "ntgcalls.dll not found under --ntgcalls-dir: $ntgcalls_dir"
fi
if [[ "$ntgcalls_count" -ne 1 ]]; then
    fail "expected exactly one ntgcalls.dll under --ntgcalls-dir, found $ntgcalls_count: $ntgcalls_dir"
fi
ntgcalls_dir="$(dirname "$ntgcalls_dll")"

locate_ffmpeg_bin() {
    # Returns the directory holding ffmpeg.exe/ffprobe.exe. The BtbN zip
    # extracts into a single nested root (ffmpeg-n*-win64-gpl-*/), with the
    # executables in <root>/bin/, so search recursively and accept either the
    # extracted root (bin/ directly under it) or the bin dir itself. Refuse
    # ambiguous inputs.
    local root="$1" hit count
    hit="$(find "$root" -type f -name ffmpeg.exe -print -quit)"
    count="$(find "$root" -type f -name ffmpeg.exe | wc -l)"
    if [[ "$count" -ne 1 || -z "$hit" ]]; then
        printf ''
        return 0
    fi
    if [[ -f "$(dirname "$hit")/ffprobe.exe" ]]; then
        printf '%s' "$(dirname "$hit")"
    else
        printf ''
    fi
}

ffmpeg_bin="$(locate_ffmpeg_bin "$ffmpeg_dir")"
if [[ -z "$ffmpeg_bin" ]]; then
    fail "ffmpeg.exe and ffprobe.exe not found under --ffmpeg-dir: $ffmpeg_dir"
fi

# --- copy ---------------------------------------------------------------------
cp "$exe" "$out/fuzzygram.exe"

# tdjson plus every other DLL (OpenSSL/zlib deps) in --tdjson-dir.
cp "$tdjson_dir/tdjson.dll" "$out/tdjson.dll"
for dll in "$tdjson_dir"/*.dll; do
    [[ -e "$dll" ]] || continue
    cp "$dll" "$out/$(basename "$dll")"
done

# ntgcalls plus every other DLL in --ntgcalls-dir.
cp "$ntgcalls_dir/ntgcalls.dll" "$out/ntgcalls.dll"
for dll in "$ntgcalls_dir"/*.dll; do
    [[ -e "$dll" ]] || continue
    cp "$dll" "$out/$(basename "$dll")"
done

# ffmpeg / ffprobe (self-contained static build) and any DLL from a shared build.
cp "$ffmpeg_bin/ffmpeg.exe"  "$out/ffmpeg.exe"
cp "$ffmpeg_bin/ffprobe.exe" "$out/ffprobe.exe"
if [[ -d "$ffmpeg_bin" ]]; then
    for dll in "$ffmpeg_bin"/*.dll; do
        [[ -e "$dll" ]] || continue
        cp "$dll" "$out/$(basename "$dll")"
    done
fi

# Icon.
cp "$icons/fuzzygram.ico" "$out/fuzzygram.ico"

# Licenses.
mkdir -p "$out/licenses"
cp -a "$licenses"/. "$out/licenses/"

echo "stage-windows.sh: staged Windows root in '$out'"
