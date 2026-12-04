#!/usr/bin/env bash
#
# check-elf-deps.sh - verify every ELF file in a stage dir has all its shared
# library dependencies resolvable.
#
# Usage:
#   check-elf-deps.sh STAGE_DIR
#
# For every ELF under STAGE_DIR it prints the DT_NEEDED entries (readelf -d)
# and runs ldd with LD_LIBRARY_PATH pointed at the staged usr/lib/fuzzygram.
# It exits 1 if ldd reports any "not found" dependency other than libtdjson /
# libntgcalls (which are resolved from the bundled dir). Non-ELF files (such
# as placeholder .so stubs) are skipped and noted.
#
# This is read-only and credential-free: it never modifies STAGE_DIR.
set -euo pipefail

stage_dir="${1:-}"

if [[ -z "$stage_dir" ]]; then
    echo "usage: check-elf-deps.sh STAGE_DIR" >&2
    exit 2
fi

if [[ ! -d "$stage_dir" ]]; then
    echo "check-elf-deps.sh: not a directory: $stage_dir" >&2
    exit 2
fi

bundled_lib_dir="$stage_dir/usr/lib/fuzzygram"

if [[ ! -d "$bundled_lib_dir" ]]; then
    echo "check-elf-deps.sh: bundled lib dir missing: $bundled_lib_dir" >&2
    exit 2
fi

export LD_LIBRARY_PATH="$bundled_lib_dir${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

elf_count=0
skipped_count=0
broken_count=0

echo "check-elf-deps.sh: scanning $stage_dir"
echo "check-elf-deps.sh: LD_LIBRARY_PATH=$LD_LIBRARY_PATH"
echo ""

while IFS= read -r -d '' file; do
    if [[ "$(file -b "$file")" == *ELF* ]]; then
        elf_count=$((elf_count + 1))
        echo "--- ELF: $file"
        echo "    DT_NEEDED:"
        readelf -d "$file" 2>/dev/null | sed -n 's/.*NEEDED.*\[\(.*\)\]/\1/p' | sed 's/^/      /'
        echo "    ldd:"
        not_found=0
        while IFS= read -r line; do
            if [[ "$line" == *"not found"* ]]; then
                lib="${line%%=>*}"
                lib="$(printf '%s' "$lib" | sed 's/[[:space:]]*$//')"
                case "$lib" in
                    libtdjson.so|libntgcalls.so)
                        echo "      (bundled) $line"
                        ;;
                    *)
                        not_found=$((not_found + 1))
                        echo "      (MISSING) $line"
                        ;;
                esac
            fi
        done < <(ldd "$file" 2>&1 || true)
        if [[ "$not_found" -gt 0 ]]; then
            echo "    RESULT: MISSING dependencies"
            broken_count=$((broken_count + 1))
        else
            echo "    RESULT: ok"
        fi
    else
        skipped_count=$((skipped_count + 1))
        echo "--- non-ELF (skipped): $file"
    fi
done < <(find "$stage_dir" -type f -print0)

echo ""
echo "summary: $elf_count ELF file(s), $skipped_count non-ELF file(s) skipped, $broken_count file(s) with missing dependencies"

if [[ "$broken_count" -gt 0 ]]; then
    echo "check-elf-deps.sh: FAIL ($broken_count file(s) have missing dependencies)"
    exit 1
fi
echo "check-elf-deps.sh: PASS"
