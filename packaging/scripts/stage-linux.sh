#!/usr/bin/env bash
#
# stage-linux.sh - assemble a Linux staging root from prebuilt inputs.
#
# Usage:
#   stage-linux.sh --bin PATH --tdjson PATH --ntgcalls PATH --icons DIR \
#                  --licenses DIR --version X.Y.Z --out DIR
#
# The result has the layout the app expects:
#   usr/bin/fuzzygram
#   usr/lib/fuzzygram/libtdjson.so
#   usr/lib/fuzzygram/libntgcalls.so
#   usr/share/applications/fuzzygram-telegram.desktop
#   usr/share/icons/hicolor/<n>x<n>/apps/fuzzygram-telegram.png
#   usr/share/licenses/fuzzygram/
#
# It is credential-free. It only copies the given inputs, never downloads.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# --- argument parsing ---------------------------------------------------------
bin=""
tdjson=""
ntgcalls=""
icons=""
licenses=""
version=""
out=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --bin)       bin="$2";       shift 2 ;;
        --tdjson)    tdjson="$2";    shift 2 ;;
        --ntgcalls)  ntgcalls="$2";  shift 2 ;;
        --icons)     icons="$2";     shift 2 ;;
        --licenses)  licenses="$2";  shift 2 ;;
        --version)   version="$2";   shift 2 ;;
        --out)       out="$2";       shift 2 ;;
        *)
            echo "stage-linux.sh: unknown argument: $1" >&2
            echo "usage: stage-linux.sh --bin PATH --tdjson PATH --ntgcalls PATH --icons DIR --licenses DIR --version X.Y.Z --out DIR" >&2
            exit 2
            ;;
    esac
done

fail() {
    echo "stage-linux.sh: $1" >&2
    exit 1
}

[[ -n "$bin" ]]      || fail "missing required argument: --bin PATH"
[[ -n "$tdjson" ]]   || fail "missing required argument: --tdjson PATH"
[[ -n "$ntgcalls" ]] || fail "missing required argument: --ntgcalls PATH"
[[ -n "$icons" ]]    || fail "missing required argument: --icons DIR"
[[ -n "$licenses" ]] || fail "missing required argument: --licenses DIR"
[[ -n "$version" ]]  || fail "missing required argument: --version X.Y.Z"
[[ -n "$out" ]]      || fail "missing required argument: --out DIR"

# --- input validation ----------------------------------------------------------
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    fail "version must match ^[0-9]+.[0-9]+.[0-9]+$ (got '$version')"
fi

[[ -f "$bin" ]]           || fail "--bin is not a regular file: $bin"
[[ -f "$tdjson" ]]        || fail "--tdjson is not a regular file: $tdjson"
[[ -f "$ntgcalls" ]]      || fail "--ntgcalls is not a regular file: $ntgcalls"
[[ -d "$icons" ]]         || fail "--icons is not a directory: $icons"
[[ -d "$licenses" ]]      || fail "--licenses is not a directory: $licenses"

desktop_file="$script_dir/../linux/fuzzygram-telegram.desktop"
[[ -f "$desktop_file" ]] || fail "desktop file not found: $desktop_file"

if [[ -d "$out" ]] && [[ -n "$(find "$out" -mindepth 1 -print -quit)" ]]; then
    fail "--out directory is not empty: $out"
fi
mkdir -p "$out"

# --- build the staging root ----------------------------------------------------
mkdir -p "$out/usr/bin"
mkdir -p "$out/usr/lib/fuzzygram"
mkdir -p "$out/usr/share/applications"
mkdir -p "$out/usr/share/licenses/fuzzygram"

# Executable.
install -m 0755 "$bin" "$out/usr/bin/fuzzygram"

# Shared libraries, resolved through symlinks into real files, 0644.
cp -L "$tdjson"   "$out/usr/lib/fuzzygram/libtdjson.so"
cp -L "$ntgcalls" "$out/usr/lib/fuzzygram/libntgcalls.so"
chmod 0644 "$out/usr/lib/fuzzygram/libtdjson.so"
chmod 0644 "$out/usr/lib/fuzzygram/libntgcalls.so"

# Desktop entry.
install -m 0644 "$desktop_file" "$out/usr/share/applications/fuzzygram-telegram.desktop"

# HiColor icons for every size present in the icons dir.
icons_copied=0
for png in "$icons"/fuzzygram-*.png; do
    [[ -e "$png" ]] || continue
    base="$(basename "$png")"
    size="$(printf '%s' "$base" | sed -n 's/^fuzzygram-\([0-9][0-9]*\)\.png$/\1/p')"
    [[ -n "$size" ]] || {
        echo "stage-linux.sh: skipping unrecognized icon name (expected fuzzygram-<size>.png): $base" >&2
        continue
    }
    target_dir="$out/usr/share/icons/hicolor/${size}x${size}/apps"
    mkdir -p "$target_dir"
    install -m 0644 "$png" "$target_dir/fuzzygram-telegram.png"
    icons_copied=$((icons_copied + 1))
done
if [[ "$icons_copied" -eq 0 ]]; then
    fail "no fuzzygram-<n>.png icons found in --icons directory: $icons"
fi

# Licenses: every file from --licenses DIR, preserving relative paths.
cp -a "$licenses"/. "$out/usr/share/licenses/fuzzygram/"

echo "stage-linux.sh: staged Linux root in '$out'"
