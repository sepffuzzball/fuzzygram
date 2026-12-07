#!/usr/bin/env bash
#
# collect-licenses.sh - gather every third-party license / notice file that must
# ship with a build into one directory.
#
# Usage:
#   collect-licenses.sh linux|windows OUT [extra dirs...]
#
# The `extra dirs` are the outputs of the fetch/build scripts that carry the
# third-party artifacts: the TDLib OUTDIR (has LICENSE_1_0.txt), the NTgCalls
# OUTDIR (has LICENSE and THIRD_PARTY_NOTICES.md), and on Windows the FFmpeg
# OUTDIR (has licenses-ffmpeg/LICENSE.txt). It copies:
#   - LICENSE-MIT, LICENSE-APACHE, packaging/licenses/THIRD_PARTY_NOTICES.md
#   - TDLib LICENSE_1_0.txt (as LICENSE_1_0.txt)
#   - NTgCalls LICENSE / THIRD_PARTY_NOTICES.md (ntgcalls- prefixed)
#   - Windows only: FFmpeg LICENSE.txt (as ffmpeg-LICENSE.txt)
#
# It exits 1 if any required file is missing: a build without complete notices is
# a hard error. Read-only over the inputs; only writes into OUT.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"

platform="${1:-}"
out="${2:-}"
if [[ $# -ge 2 ]]; then
    shift 2
fi
extra_dirs=("$@")

if [[ -z "$platform" || -z "$out" ]]; then
    echo "usage: collect-licenses.sh linux|windows OUT [extra dirs...]" >&2
    exit 2
fi

fail() {
    echo "collect-licenses.sh: $1" >&2
    exit 1
}

case "$platform" in
    linux|windows) ;;
    *) fail "unknown platform '$platform' (expected linux or windows)" ;;
esac

mkdir -p "$out"

# Resolve the source for a file by name within the repo root or any extra dir.
find_in_dirs() {
    local base="$1" d hit
    if [[ -f "$repo_root/$base" ]]; then
        printf '%s\n' "$repo_root/$base"
        return 0
    fi
    for d in "${extra_dirs[@]}"; do
        if [[ -f "$d/$base" ]]; then
            printf '%s\n' "$d/$base"
            return 0
        fi
    done
    for d in "${extra_dirs[@]}"; do
        hit="$(find "$d" -name "$(basename "$base")" -print -quit 2>/dev/null || true)"
        if [[ -n "$hit" ]]; then
            printf '%s\n' "$hit"
            return 0
        fi
    done
    return 1
}

copy_one() {
    local src="$1" dst="$2"
    [[ -z "$src" ]] && return 1
    cp -f "$src" "$out/$dst"
}

# Fuzzygram's own licenses and the bundled third-party notices.
copy_one "$repo_root/LICENSE-MIT" "LICENSE-MIT" || fail "LICENSE-MIT missing in repo root"
copy_one "$repo_root/LICENSE-APACHE" "LICENSE-APACHE" || fail "LICENSE-APACHE missing in repo root"
copy_one "$repo_root/packaging/licenses/THIRD_PARTY_NOTICES.md" "THIRD_PARTY_NOTICES.md" \
    || fail "packaging/licenses/THIRD_PARTY_NOTICES.md missing"

# TDLib (Boost Software License 1.0). build-tdlib-*.sh copies LICENSE_1_0.txt to
# the OUTDIR it was given; pass that dir here as an extra dir.
tdlib_lic="$(find_in_dirs "LICENSE_1_0.txt")" \
    || fail "TDLib LICENSE_1_0.txt not found (build TDLib first or pass its OUTDIR as an extra dir)"
copy_one "$tdlib_lic" "LICENSE_1_0.txt"

# NTgCalls (LGPL-3.0). fetch-ntgcalls.sh extracts the archive carrying its own
# notices; pass that OUTDIR as an extra dir.
ntg_lic="$(find_in_dirs "LICENSE")" \
    || fail "NTgCalls LICENSE not found (run fetch-ntgcalls.sh first and pass its OUTDIR)"
copy_one "$ntg_lic" "ntgcalls-LICENSE"

ntg_notices="$(find_in_dirs "THIRD_PARTY_NOTICES.md")" \
    || fail "NTgCalls THIRD_PARTY_NOTICES.md not found (run fetch-ntgcalls.sh first and pass its OUTDIR)"
copy_one "$ntg_notices" "ntgcalls-THIRD_PARTY_NOTICES.md"

if [[ "$platform" == "windows" ]]; then
    # FFmpeg's license comes only from the licenses-ffmpeg/ dir that
    # fetch-ffmpeg-windows.sh writes next to the extraction; do not fall back
    # to any other LICENSE.txt, which could be a different project's.
    ffmpeg_lic=""
    for d in "${extra_dirs[@]}"; do
        hit="$(find "$d" -type f -path '*/licenses-ffmpeg/LICENSE.txt' -print -quit 2>/dev/null || true)"
        if [[ -n "$hit" ]]; then
            ffmpeg_lic="$hit"
            break
        fi
    done
    [[ -n "$ffmpeg_lic" ]] \
        || fail "FFmpeg licenses-ffmpeg/LICENSE.txt not found (run fetch-ffmpeg-windows.sh first and pass its OUTDIR)"
    copy_one "$ffmpeg_lic" "ffmpeg-LICENSE.txt"
fi

echo "collect-licenses.sh: collected license files into '$out'"
_f=
for _f in "$out"/*; do
    echo "  $(basename "$_f")"
done
