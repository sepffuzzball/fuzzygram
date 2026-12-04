# Fuzzygram packaging

Credential-free scripts that turn **prebuilt** inputs (a built `fuzzygram`
binary, TDLib/NTgCalls shared libraries, icons, licenses) into installable
packages. Nothing here downloads at build time except the two `fetch-*` scripts,
which verify pinned checksums. macOS packaging is deferred and intentionally
not present.

All scripts are bash, are `set -euo pipefail`, never use `eval`, always quote
variables, and only touch the directory they are told to.

## What does what

| Script | Purpose | Takes | Produces |
| --- | --- | --- | --- |
| `scripts/stage-linux.sh` | Assemble a Linux staging root | `--bin`, `--tdjson`, `--ntgcalls`, `--icons`, `--licenses`, `--version`, `--out` | `usr/bin/fuzzygram`, `usr/lib/fuzzygram/{libtdjson.so,libntgcalls.so}`, desktop entry + hicolor icons, licenses |
| `scripts/check-elf-deps.sh` | Verify every ELF in a stage resolves its deps | `STAGE_DIR` | report; exits 1 on missing deps |
| `scripts/build-deb.sh` | Build a `.deb` | `--stage`, `--version`, `--out` | `fuzzygram_<version>_amd64.deb` |
| `scripts/build-arch.sh` | Build an Arch `.pkg.tar.zst` | `--stage`, `--version`, `--out` `[--syncdeps]` | `fuzzygram-<version>-1-x86_64.pkg.tar.zst` |
| `scripts/stage-windows.sh` | Assemble a Windows stage (Inno Setup) | `--exe`, `--tdjson-dir`, `--ntgcalls-dir`, `--ffmpeg-dir`, `--icons`, `--licenses`, `--out` | a Windows stage dir |
| `scripts/fetch-ntgcalls.sh` | Download pinned NTgCalls v3.0.7 shared lib | `linux\|windows`, `OUTDIR` | extracted lib, printed path |
| `scripts/fetch-ffmpeg-windows.sh` | Download pinned BtbN FFmpeg LGPL win64 static build | `OUTDIR` | `bin/` with `ffmpeg.exe` / `ffprobe.exe`, `licenses-ffmpeg/` |

## Local flow (Debian, from prebuilt inputs)

```sh
cargo build --release --locked --features desktop --bin fuzzygram

packaging/scripts/fetch-ntgcalls.sh linux /tmp/ntg

# A directory that contains only the license files (LICENSE-MIT, LICENSE-APACHE).
mkdir -p /tmp/fuzzygram-licenses
cp LICENSE-MIT LICENSE-APACHE /tmp/fuzzygram-licenses/

packaging/scripts/stage-linux.sh \
  --bin target/release/fuzzygram \
  --tdjson /path/to/libtdjson.so \
  --ntgcalls /tmp/ntg/lib/libntgcalls.so \
  --icons /path/to/icons \
  --licenses /tmp/fuzzygram-licenses \
  --version 0.1.0 --out /tmp/stage

packaging/scripts/check-elf-deps.sh /tmp/stage
packaging/scripts/build-deb.sh --stage /tmp/stage --version 0.1.0 --out /tmp/dist
```

## Local flow (Arch, from prebuilt inputs)

The stage from the Debian flow can be reused. `build-arch.sh` refuses to run as
root and defaults to `makepkg -f --nodeps` (use `--syncdeps` to let makepkg
resolve dependencies first).

```sh
packaging/scripts/build-arch.sh --stage /tmp/stage --version 0.1.0 --out /tmp/dist
```

## Windows

`stage-windows.sh` runs in Git Bash (as on `windows-latest`) and assembles a
stage dir with `fuzzygram.exe`, `tdjson.dll` (+ any DLLs shipped next to it),
`ntgcalls.dll` (+ any DLLs next to it), `ffmpeg.exe`, `ffprobe.exe`,
`fuzzygram.ico`, and `licenses/`. `packaging/windows/fuzzygram.iss` is then
compiled with Inno Setup 6:

```text
iscc /DAppVersion=0.1.0 /DStageDir=C:\path\to\stage /DOutputDir=C:\path\to\dist fuzzygram.iss
```

## Pinned external artifacts

- NTgCalls `v3.0.7` (`ntgcalls.linux-x86_64-shared_libs.zip` and
  `ntgcalls.windows-x86_64-shared_libs.zip`). Linux hash from
  `docs/ntgcalls-spike.md`; Windows hash computed locally in this repo's
  history (see `fetch-ntgcalls.sh`).
- FFmpeg BtbN build, tag `autobuild-2026-12-04-12-45`, asset
  `ffmpeg-n8.1.4-3-gdda796fddf-win64-lgpl-8.1.zip`. The static LGPL win64 build
  is self-contained (no DLL beside `ffmpeg.exe`/`ffprobe.exe`) and its compiled
  configuration enables `--enable-libopus` and `--enable-libvpx` (needed for
  libopus encode, ogg mux, libvpx-vp9 decode). The hash is in
  `fetch-ffmpeg-windows.sh`.
