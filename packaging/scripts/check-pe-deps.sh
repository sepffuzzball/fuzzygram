#!/usr/bin/env bash
#
# check-pe-deps.sh - verify every PE (*.exe / *.dll) in a Windows stage has only
# resolvable imports.
#
# Usage:
#   check-pe-deps.sh STAGE_DIR [--vc-redist DIR] [--ucrt-redist DIR]
#
# A dependency is resolved if it is: a file already present in STAGE (app-local),
# an allowed Windows system DLL, an api-ms-*/ext-ms-* forwarding DLL, or an
# app-local VC runtime / UCRT DLL that is copied into STAGE from the given
# redist dir. VCRUNTIME140*, MSVCP140* and UCRTBASE are intentionally NOT
# allowlisted - they must be deployed app-local. The script exits 1 if any
# import cannot be resolved. It also verifies, via the same lister, that every
# PE file in the stage (including any runtime DLLs copied in) is an x64 image.
#
# Windows-only tooling (it runs in Git Bash on windows-latest). The dependency
# lister is dumpbin (located through the VS install found by vswhere) when
# available, otherwise objdump -p - whichever it picks is reported.
set -euo pipefail

stage_dir=""
vc_redist=""
ucrt_redist=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --vc-redist)   vc_redist="$2";   shift 2 ;;
        --ucrt-redist) ucrt_redist="$2"; shift 2 ;;
        --*) echo "check-pe-deps.sh: unknown option: $1" >&2; exit 2 ;;
        *) stage_dir="$1"; shift 1 ;;
    esac
done

fail() {
    echo "check-pe-deps.sh: $1" >&2
    exit 1
}

[[ -n "$stage_dir" ]] || { echo "usage: check-pe-deps.sh STAGE_DIR [--vc-redist DIR] [--ucrt-redist DIR]" >&2; exit 2; }
[[ -d "$stage_dir" ]] || fail "not a directory: $stage_dir"

shopt -s nocasematch

# --- pick a dependency lister ---------------------------------------------------
find_dumpbin() {
    if command -v dumpbin >/dev/null 2>&1; then
        printf 'dumpbin\n'
        return 0
    fi
    local vswhere="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
    if [[ -x "$vswhere" ]]; then
        local vs found
        vs="$("$vswhere" -latest -products '*' \
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 \
            -property installationPath 2>/dev/null | head -n1)"
        if [[ -n "$vs" ]]; then
            found="$(find "$vs/VC/Tools/MSVC" -name dumpbin.exe \
                -path '*Hostx64/x64*' -print -quit 2>/dev/null || true)"
            [[ -n "$found" ]] && printf '%s\n' "$found"
        fi
    fi
}

lister="$(find_dumpbin)"
if [[ -z "$lister" ]] && command -v objdump >/dev/null 2>&1; then
    lister="objdump"
fi
[[ -n "$lister" ]] || fail "no PE dependency lister available (dumpbin/objdump)"
echo "check-pe-deps.sh: dependency lister: $lister"

list_imports() {
    local file="$1"
    if [[ "$lister" == "dumpbin" || "$lister" == *dumpbin* ]]; then
        "$lister" /nologo /dependents "$file" 2>/dev/null \
            | grep -oiE '[A-Za-z0-9_.-]+\.dll' | sort -u
    else
        "$lister" -p "$file" 2>/dev/null \
            | sed -n 's/^[[:space:]]*DLL Name:[[:space:]]*\(.*\)/\1/p' | tr -d '\r'
    fi
}

# Exact Windows system DLLs that a self-contained binary may import (lowercase).
allowed_exact=(
    kernel32.dll user32.dll gdi32.dll advapi32.dll shell32.dll ole32.dll oleaut32.dll
    ws2_32.dll crypt32.dll bcrypt.dll ntdll.dll secur32.dll iphlpapi.dll winmm.dll
    dwmapi.dll uxtheme.dll imm32.dll comdlg32.dll comctl32.dll shlwapi.dll version.dll
    dbghelp.dll userenv.dll powrprof.dll propsys.dll avrt.dll opengl32.dll dxgi.dll
)

deployed=()

is_present() {
    local name="$1" base d
    base="$(basename "$name")"
    [[ -f "$stage_dir/$base" ]] && return 0
    for d in "${deployed[@]}"; do
        [[ "$d" == "$base" ]] && return 0
    done
    return 1
}

is_known_system() {
    local n e
    n="${1,,}"
    for e in "${allowed_exact[@]}"; do
        [[ "$n" == "$e" ]] && return 0
    done
    case "$n" in
        api-ms-win-*|ext-ms-*|mf*|d3d*) return 0 ;;
    esac
    return 1
}

is_vc_runtime() {
    local n
    n="${1,,}"
    case "$n" in
        vcruntime*.dll|msvcp*.dll|concrt140.dll|ucrtbase.dll) return 0 ;;
    esac
    return 1
}

copy_runtime() {
    local name="$1" base src=""
    base="$(basename "$name")"
    if [[ "${base,,}" == "ucrtbase.dll" ]]; then
        [[ -n "$ucrt_redist" ]] || return 1
        src="$(find "$ucrt_redist" -iname "$base" -print -quit 2>/dev/null || true)"
    else
        [[ -n "$vc_redist" ]] || return 1
        src="$(find "$vc_redist" -iname "$base" -print -quit 2>/dev/null || true)"
    fi
    [[ -n "$src" ]] || return 1
    cp -f "$src" "$stage_dir/$base"
    deployed+=("$base")
    return 0
}

# is_x64: whether a staged PE is an x64 (AMD64) image. Uses the lister already
# picked: dumpbin /headers prints "machine (x64)" for x64 and "machine (ARM64)"
# for arm64; objdump -f prints "file format pei-x86-64" for x64 and pei-i386 /
# pei-aarch64 for the others. Anything that cannot be proven x64 is rejected.
is_x64() {
    local file="$1" out desc
    if [[ "$lister" == "dumpbin" || "$lister" == *dumpbin* ]]; then
        out="$("$lister" /nologo /headers "$file" 2>/dev/null || true)"
        desc="$(printf '%s\n' "$out" | sed -n 's/^[[:space:]]*machine[[:space:]]*(\(.*\))/\1/p' \
            | head -n1 | tr -d '\r')"
        [[ "$desc" == "x64" || "$desc" == "AMD64" ]] && return 0
        return 1
    fi
    out="$("$lister" -f "$file" 2>/dev/null || true)"
    printf '%s\n' "$out" | grep -q 'pei-x86-64' && return 0
    return 1
}

pe_count=0
import_count=0
bad_count=0
machine_bad=0

echo "check-pe-deps.sh: scanning $stage_dir"
echo ""

while IFS= read -r -d '' pe; do
    pe_count=$((pe_count + 1))
    echo "--- $pe"
    while IFS= read -r imp; do
        [[ -z "$imp" ]] && continue
        imp="${imp%$'\r'}"
        import_count=$((import_count + 1))
        if is_present "$imp"; then
            echo "    (in stage) $imp"
        elif is_known_system "$imp"; then
            echo "    (system)  $imp"
        elif is_vc_runtime "$imp"; then
            if copy_runtime "$imp"; then
                echo "    (app-local) $imp"
            else
                echo "    (MISSING) $imp"
                bad_count=$((bad_count + 1))
            fi
        else
            echo "    (MISSING) $imp"
            bad_count=$((bad_count + 1))
        fi
    done < <(list_imports "$pe")
done < <(find "$stage_dir" -type f \( -iname '*.exe' -o -iname '*.dll' \) -print0)

# --- machine type: every staged PE (including any runtime DLLs copied above) --
echo ""
echo "check-pe-deps.sh: verifying PE machine type (x64 only)"
while IFS= read -r -d '' pe; do
    if ! is_x64 "$pe"; then
        echo "    (NON-x64) $pe"
        machine_bad=$((machine_bad + 1))
    fi
done < <(find "$stage_dir" -type f \( -iname '*.exe' -o -iname '*.dll' \) -print0)

echo ""
echo "summary: $pe_count PE file(s), $import_count import(s), $bad_count unresolved, $machine_bad non-x64 PE file(s)"

if [[ "$bad_count" -gt 0 || "$machine_bad" -gt 0 ]]; then
    echo "check-pe-deps.sh: FAIL ($bad_count unresolved import(s), $machine_bad non-x64 PE file(s))"
    exit 1
fi
echo "check-pe-deps.sh: PASS"
