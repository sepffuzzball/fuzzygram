#!/usr/bin/env bash
#
# build-arch.sh - build an Arch Linux package (.pkg.tar.zst) from a staged root.
#
# Usage:
#   build-arch.sh --stage DIR --version X.Y.Z --out DIR [--syncdeps]
#
# It tars the stage into a source tarball next to the copied PKGBUILD, fills in
# pkgver and the real sha256sums, and runs makepkg. By default it uses
# `makepkg -f --nodeps`; passing --syncdeps switches to `makepkg -f --syncdeps`.
# It refuses to run as root (makepkg's own warning is avoided).
#
# Output: <out>/fuzzygram-<version>-1-x86_64.pkg.tar.zst
#
# Credential-free: it only reads the stage and the PKGBUILD.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

stage=""
version=""
out=""
use_syncdeps=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --stage)     stage="$2"; shift 2 ;;
        --version)   version="$2"; shift 2 ;;
        --out)       out="$2"; shift 2 ;;
        --syncdeps)  use_syncdeps=1; shift 1 ;;
        *)
            echo "build-arch.sh: unknown argument: $1" >&2
            echo "usage: build-arch.sh --stage DIR --version X.Y.Z --out DIR [--syncdeps]" >&2
            exit 2
            ;;
    esac
done

fail() {
    echo "build-arch.sh: $1" >&2
    exit 1
}

# makepkg should be run as an unprivileged user.
if [[ "$EUID" -eq 0 ]]; then
    fail "run as a non-root user (makepkg will not run as root)"
fi

[[ -n "$stage" ]]   || fail "missing required argument: --stage DIR"
[[ -n "$version" ]] || fail "missing required argument: --version X.Y.Z"
[[ -n "$out" ]]     || fail "missing required argument: --out DIR"

if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    fail "version must match ^[0-9]+.[0-9]+.[0-9]+$ (got '$version')"
fi

[[ -d "$stage" ]] || fail "--stage is not a directory: $stage"
pkgbuild_template="$script_dir/../arch/PKGBUILD"
[[ -f "$pkgbuild_template" ]] || fail "PKGBUILD template not found: $pkgbuild_template"

command -v makepkg >/dev/null 2>&1 || fail "makepkg not found on PATH"
command -v tar >/dev/null 2>&1 || fail "tar not found on PATH"
command -v sha256sum >/dev/null 2>&1 || fail "sha256sum not found on PATH"

mkdir -p "$out"

workdir="$(mktemp -d "${TMPDIR:-/tmp}/fuzzygram-arch.XXXXXX")"

# Build the source tarball: top-level dir is fuzzygram-<version>/, contents are
# the staged root (usr/...).
srctree="$workdir/fuzzygram-$version"
mkdir -p "$srctree"
cp -a "$stage/." "$srctree/"
tar -C "$workdir" -czf "$workdir/fuzzygram-$version.tar.gz" "fuzzygram-$version"

src_hash="$(sha256sum "$workdir/fuzzygram-$version.tar.gz" | awk '{print $1}')"

sed -e "s/@VERSION@/$version/g" -e "s/@SHA256@/$src_hash/g" \
    "$pkgbuild_template" > "$workdir/PKGBUILD"

echo "build-arch.sh: source tarball sha256 = $src_hash"

# Ensure makepkg always emits .pkg.tar.zst regardless of the host's default
# PKGEXT. Prefer the system makepkg.conf, but override the extension settings;
# if none is available, write a minimal config with the required variables.
mkconf="$workdir/makepkg.conf"
if [[ -r /etc/makepkg.conf ]]; then
    cp /etc/makepkg.conf "$mkconf"
    printf "\nSRCEXT='.src.tar.gz'\nPKGEXT='.pkg.tar.zst'\n" >> "$mkconf"
else
    cat > "$mkconf" <<'EOF'
CARCH="x86_64"
CHOST="x86_64-pc-linux-gnu"
SRCEXT='.src.tar.gz'
PKGEXT='.pkg.tar.zst'
EOF
fi

if [[ "$use_syncdeps" -eq 1 ]]; then
    makepkg_cmd=(makepkg --config "$mkconf" -f --syncdeps)
else
    makepkg_cmd=(makepkg --config "$mkconf" -f --nodeps)
fi

(cd "$workdir" && "${makepkg_cmd[@]}")

pkg_file="$workdir/fuzzygram-$version-1-x86_64.pkg.tar.zst"
[[ -f "$pkg_file" ]] || fail "makepkg did not produce $pkg_file"

install -m 0644 "$pkg_file" "$out/$(basename "$pkg_file")"
rm -rf "$workdir"

echo "build-arch.sh: wrote $out/fuzzygram-$version-1-x86_64.pkg.tar.zst"
