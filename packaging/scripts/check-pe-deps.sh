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
# import cannot be resolved, if a lister fails or prints nothing parsable, or
# if a PE reports zero imports (every real Windows PE imports at least
# kernel32 or an api-ms-* CRT stub). It also verifies, via the same lister,
# that every PE file in the stage (including any runtime DLLs copied in) is an
# x64 image.
#
# Windows-only tooling (it runs in Git Bash on windows-latest). The dependency
# lister is dumpbin (located through the VS install found by vswhere) when
# available, otherwise objdump -p - whichever it picks is reported. dumpbin is
# invoked with dash options (-nologo) and with MSYS path conversion disabled:
# under Git Bash, slash-form flags are rewritten to Windows paths and dumpbin
# then prints nothing usable.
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

if [[ "$lister" == "dumpbin" || "$lister" == *dumpbin* ]]; then
    # Belt and braces against MSYS argument munging of the dash options.
    export MSYS_NO_PATHCONV=1
    export MSYS2_ARG_CONV_EXCL='*'
    run_list="list_imports_dumpbin"
    run_machine="machine_dumpbin"
else
    run_list="list_imports_objdump"
    run_machine="machine_objdump"
fi

# show_list_fail: dump the head of a failed/unparsable lister capture so the
# CI log says why, instead of silently reporting zero imports.
show_list_fail() {
    local file="$1" out="$2"
    echo "    (lister output head; see above for the error):"
    printf '%s\n' "$out" | head -n 20 | sed 's/^/        /'
}

list_imports_dumpbin() {
    local file="$1" out rc
    out="$("$lister" -nologo -dependents "$file" 2>&1)"
    rc=$?
    if [[ "$rc" -ne 0 ]]; then
        echo "check-pe-deps.sh: dumpbin exited $rc for $file:" >&2
        printf '%s\n' "$out" | head -n 20 | sed 's/^/    /' >&2
        return 1
    fi
    printf '%s\n' "$out" | grep -oiE '[A-Za-z0-9_.-]+\.dll' | sort -u
    rc=${PIPESTATUS[0]}
    if [[ "$rc" -ne 0 ]]; then
        echo "check-pe-deps.sh: grep/sort failed ($rc) on dumpbin output for $file:" >&2
        printf '%s\n' "$out" | head -n 20 | sed 's/^/    /' >&2
        return 1
    fi
    return 0
}

list_imports_objdump() {
    local file="$1" out rc
    out="$("$lister" -p "$file" 2>&1)"
    rc=$?
    if [[ "$rc" -ne 0 ]]; then
        echo "check-pe-deps.sh: objdump exited $rc for $file:" >&2
        printf '%s\n' "$out" | head -n 20 | sed 's/^/    /' >&2
        return 1
    fi
    printf '%s\n' "$out" | sed -n 's/^[[:space:]]*DLL Name:[[:space:]]*\(.*\)/\1/p' | tr -d '\r'
    rc=${PIPESTATUS[0]}
    if [[ "$rc" -ne 0 ]]; then
        echo "check-pe-deps.sh: sed/tr failed ($rc) on objdump output for $file:" >&2
        printf '%s\n' "$out" | head -n 20 | sed 's/^/    /' >&2
        return 1
    fi
    return 0
}

list_imports() {
    "$run_list" "$1"
}

# Exact Windows system DLLs that a self-contained binary may import (lowercase).
# The avicap32..mswsock names are System32 DLLs present on every supported
# Windows 10/11 install.
allowed_exact=(
    kernel32.dll user32.dll gdi32.dll advapi32.dll shell32.dll ole32.dll oleaut32.dll
    ws2_32.dll crypt32.dll bcrypt.dll ntdll.dll secur32.dll iphlpapi.dll winmm.dll
    dwmapi.dll uxtheme.dll imm32.dll comdlg32.dll comctl32.dll shlwapi.dll version.dll
    dbghelp.dll userenv.dll powrprof.dll propsys.dll avrt.dll opengl32.dll dxgi.dll
    avicap32.dll cfgmgr32.dll dnsapi.dll dwrite.dll msimg32.dll normaliz.dll
    rpcrt4.dll usp10.dll bcryptprimitives.dll d2d1.dll ncrypt.dll combase.dll
    mmdevapi.dll msdmo.dll mswsock.dll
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

# is_x64: whether a staged PE is an x64 (AMD64) image, proven by the same
# lister. dumpbin /headers prints e.g. "            8664 machine (x64)"
# (possibly CRLF-terminated); objdump -f prints "file format pei-x86-64".
# A lister failure or an unparsable header counts as not-x64 and is reported.
machine_dumpbin() {
    local file="$1" out rc desc
    out="$("$lister" -nologo -headers "$file" 2>&1)"
    rc=$?
    if [[ "$rc" -ne 0 ]]; then
        echo "check-pe-deps.sh: dumpbin -headers exited $rc for $file:" >&2
        printf '%s\n' "$out" | head -n 20 | sed 's/^/    /' >&2
        return 1
    fi
    desc="$(printf '%s\n' "$out" | sed -En 's/.*machine[[:space:]]+\((.*)\).*/\1/p' \
        | head -n1 | tr -d '\r' | tr '[:upper:]' '[:lower:]')"
    if [[ -z "$desc" ]]; then
        echo "check-pe-deps.sh: no 'machine (...)' header line found for $file; dumpbin said:" >&2
        printf '%s\n' "$out" | head -n 20 | sed 's/^/    /' >&2
        return 1
    fi
    [[ "$desc" == "x64" || "$desc" == "amd64" ]] && return 0
    return 1
}

machine_objdump() {
    local file="$1" out rc
    out="$("$lister" -f "$file" 2>&1)"
    rc=$?
    if [[ "$rc" -ne 0 ]]; then
        echo "check-pe-deps.sh: objdump -f exited $rc for $file:" >&2
        printf '%s\n' "$out" | head -n 20 | sed 's/^/    /' >&2
        return 1
    fi
    if ! printf '%s\n' "$out" | grep -q 'pei-x86-64'; then
        echo "check-pe-deps.sh: no pei-x86-64 header for $file; objdump said:" >&2
        printf '%s\n' "$out" | head -n 5 | sed 's/^/    /' >&2
        return 1
    fi
    return 0
}

is_x64() {
    "$run_machine" "$1"
}

pe_count=0
import_count=0
bad_count=0
machine_bad=0
list_bad=0

echo "check-pe-deps.sh: scanning $stage_dir"
echo ""

while IFS= read -r -d '' pe; do
    pe_count=$((pe_count + 1))
    echo "--- $pe"
    if ! imports="$(list_imports "$pe")"; then
        list_bad=$((list_bad + 1))
        continue
    fi
    n_imports=0
    while IFS= read -r imp; do
        [[ -z "$imp" ]] && continue
        imp="${imp%$'\r'}"
        n_imports=$((n_imports + 1))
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
    done < <(printf '%s\n' "$imports")
    if [[ "$n_imports" -eq 0 ]]; then
        echo "    (NO IMPORTS) lister printed no imports for $pe; a real Windows PE imports at least kernel32 or an api-ms-* CRT DLL"
        show_list_fail "$pe" "$imports"
        bad_count=$((bad_count + 1))
    fi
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
echo "summary: $pe_count PE file(s), $import_count import(s), $bad_count unresolved, $list_bad lister failure(s), $machine_bad non-x64 PE file(s)"

if [[ "$bad_count" -gt 0 || "$list_bad" -gt 0 || "$machine_bad" -gt 0 ]]; then
    echo "check-pe-deps.sh: FAIL ($bad_count unresolved import(s), $list_bad lister failure(s), $machine_bad non-x64 PE file(s))"
    exit 1
fi
echo "check-pe-deps.sh: PASS"
