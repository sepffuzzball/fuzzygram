#!/usr/bin/env bash
#
# build-deb.sh - build a Debian package from a staged Linux root.
#
# Usage:
#   build-deb.sh --stage DIR --version X.Y.Z --out DIR
#
# It copies STAGE into a throwaway package tree, writes DEBIAN/control from
# packaging/debian/control.in (version and Installed-Size substituted), then
# runs dpkg-deb --root-owner-group --build. Output:
#   <out>/fuzzygram_<version>_amd64.deb
#
# Credential-free: it only reads the stage and writes the .deb.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

stage=""
version=""
out=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --stage)   stage="$2";   shift 2 ;;
        --version) version="$2"; shift 2 ;;
        --out)     out="$2";     shift 2 ;;
        *)
            echo "build-deb.sh: unknown argument: $1" >&2
            echo "usage: build-deb.sh --stage DIR --version X.Y.Z --out DIR" >&2
            exit 2
            ;;
    esac
done

fail() {
    echo "build-deb.sh: $1" >&2
    exit 1
}

[[ -n "$stage" ]]   || fail "missing required argument: --stage DIR"
[[ -n "$version" ]] || fail "missing required argument: --version X.Y.Z"
[[ -n "$out" ]]     || fail "missing required argument: --out DIR"

if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    fail "version must match ^[0-9]+.[0-9]+.[0-9]+$ (got '$version')"
fi

[[ -d "$stage" ]] || fail "--stage is not a directory: $stage"
[[ -d "$script_dir/../debian" ]] || fail "control template dir missing: $script_dir/../debian"
control_template="$script_dir/../debian/control.in"
[[ -f "$control_template" ]] || fail "control template not found: $control_template"

command -v dpkg-deb >/dev/null 2>&1 || fail "dpkg-deb not found on PATH"

mkdir -p "$out"

workdir="$(mktemp -d "${TMPDIR:-/tmp}/fuzzygram-deb.XXXXXX")"
trap 'rm -rf "$workdir"' EXIT

pkgroot="$workdir/pkgroot"
mkdir -p "$pkgroot"

# Assemble the package tree from the stage and write the control file.
cp -a "$stage/." "$pkgroot/"

installed_size="$(du -sk "$pkgroot" | cut -f1)"

mkdir -p "$pkgroot/DEBIAN"
sed -e "s/@VERSION@/$version/g" -e "s/@INSTALLED_SIZE@/$installed_size/g" \
    "$control_template" > "$pkgroot/DEBIAN/control"

deb="$out/fuzzygram_${version}_amd64.deb"
dpkg-deb --root-owner-group --build "$pkgroot" "$deb"

echo "build-deb.sh: wrote $deb"
