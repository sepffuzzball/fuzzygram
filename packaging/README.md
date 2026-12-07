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
| `scripts/fetch-ffmpeg-windows.sh` | Download pinned BtbN FFmpeg GPL win64 static build | `OUTDIR` | `bin/` with `ffmpeg.exe` / `ffprobe.exe`, `licenses-ffmpeg/` |
| `scripts/build-tdlib-linux.sh` | Build the pinned TDLib `tdjson` shared lib for Linux | `OUTDIR` | `libtdjson.so`, `LICENSE_1_0.txt` |
| `scripts/build-tdlib-windows.sh` | Build the pinned TDLib `tdjson.dll` for Windows (MSVC x64, static CRT) | `OUTDIR` | `tdjson.dll`, `LICENSE_1_0.txt` |
| `scripts/collect-licenses.sh` | Gather every required third-party license / notice into one dir | `linux\|windows`, `OUT`, `[extra dirs...]` | license files under `OUT` |
| `scripts/check-pe-deps.sh` | Verify every PE import in a Windows stage resolves | `STAGE_DIR` `[--vc-redist DIR] [--ucrt-redist DIR]` | report; exits 1 on unresolved imports or a non-x64 PE; copies missing VC/UCRT app-local |

## Local flow (Debian, from prebuilt inputs)

```sh
cargo build --release --locked --features desktop --bin fuzzygram

packaging/scripts/fetch-ntgcalls.sh linux /tmp/ntg
packaging/scripts/build-tdlib-linux.sh /tmp/tdlib

# Gather every license/notice the build must ship (TDLib, NTgCalls, Fuzzygram).
packaging/scripts/collect-licenses.sh linux /tmp/fuzzygram-licenses /tmp/tdlib /tmp/ntg

packaging/scripts/stage-linux.sh \
  --bin target/release/fuzzygram \
  --tdjson /tmp/tdlib/libtdjson.so \
  --ntgcalls /tmp/ntg/lib/libntgcalls.so \
  --icons /path/to/icons \
  --licenses /tmp/fuzzygram-licenses \
  --version 0.1.0 --out /tmp/stage

packaging/scripts/check-elf-deps.sh /tmp/stage
packaging/scripts/build-deb.sh --stage /tmp/stage --version 0.1.0 --out /tmp/dist
```

Note: `build-tdlib-linux.sh` installs the native build deps (cmake, gperf, php,
libssl, zlib) and needs root when run on a Debian/Ubuntu host; inside the CI
container it is already root.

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

The Fuzzygram binary on Windows is built with a static MSVC runtime, so it does
not import vcruntime / msvcp / ucrtbase by itself, but the bundled `tdjson.dll`
and `ntgcalls.dll` are built with `/MD` (the MSVC shared runtime). Those imports
are deliberately not allowlisted: `check-pe-deps.sh` must copy `vcruntime140.dll`,
`vcruntime140_1.dll`, `msvcp140.dll`, and `ucrtbase.dll` from the VS / Windows SDK
redist into the stage dir so the installed app is self-contained. On Linux the
same resolution rule is enforced by `check-elf-deps.sh`, which treats the staged
`usr/lib/fuzzygram` dir as the bundled library dir.

## Runtime deployment

- **Linux packages** place `fuzzygram` in `usr/bin` and the bundled
  `libtdjson.so` / `libntgcalls.so` in `usr/lib/fuzzygram`. The app resolves the
  bundled dir relative to the executable and its parent `lib/fuzzygram`; ffmpeg /
  ffprobe are the distribution's binaries (a declared package dependency), not
  bundled.
- **Windows installer** places everything in the install dir, next to
  `fuzzygram.exe`: `tdjson.dll`, `ntgcalls.dll`, `ffmpeg.exe`, `ffprobe.exe`, and
  the app-local VC runtime / UCRT DLLs. The bundled dir on Windows is the
  executable's own directory.
- TDLib and NTgCalls are loaded at runtime (not linked at build time), so the
  app's license notices in `packaging/licenses/THIRD_PARTY_NOTICES.md` document
  that they are dynamically loaded and replaceable.

## Release flow (CI)

`.github/workflows/release.yml` implements the release pipeline. It runs on a
`v*` tag push and on manual `workflow_dispatch`:

- `meta` resolves the version from `Cargo.toml`, and on a tag requires it to be
  a valid `vMAJOR.MINOR.PATCH`, to equal `v<version>`, and for the tagged commit
  to be an ancestor of `origin/main`. A manual dispatch without the
  `FUZZYGRAM_API_ID` / `FUZZYGRAM_API_HASH` secrets still builds, but appends
  `-nocreds` to every artifact name.
- `linux-build` (Debian bookworm) builds TDLib from the pinned commit (cached by
  commit + script hash), builds the app, assembles the stage, verifies ELF deps,
  and builds the `.deb`.
- `arch-package` (Arch container) reuses the Linux stage and builds the
  `.pkg.tar.zst` as a non-root user.
- `windows-build` (windows-latest, Git Bash) builds TDLib (`tdjson.dll`,
  `x64-windows-static` triplet, static MSVC runtime), builds the app with a
  static CRT, stages the installer inputs, runs `check-pe-deps.sh`, then compiles
  the Inno Setup installer.
- Each `smoke-*` job installs the built package and runs
  `fuzzygram --self-check`, and on a tag additionally requires the report to say
  `api_credentials: baked`.
- `publish` (tag only) downloads the three installers, writes a `SHA256SUMS`
  file, refuses to run if a release for the tag already exists, creates a draft
  release with all four assets, and only then un-drafts it. A manual dispatch
  never publishes.

## Pinned external artifacts

- NTgCalls `v3.0.7` (`ntgcalls.linux-x86_64-shared_libs.zip` and
  `ntgcalls.windows-x86_64-shared_libs.zip`). Linux hash from
  `docs/ntgcalls-spike.md`; Windows hash computed locally in this repo's
  history (see `fetch-ntgcalls.sh`).
- FFmpeg BtbN build, tag `autobuild-2026-12-04-12-45`, asset
  `ffmpeg-n9.1-10-g918444b930-win64-gpl-9.1.zip`. The static GPL win64 build is
  self-contained (no DLL beside `ffmpeg.exe`/`ffprobe.exe`) and its compiled
  configuration enables `--enable-gpl --enable-version3 --enable-libx264
  --enable-libopus` and `--enable-libvpx` (needed for libx264 video-note and
  animation encodes, libopus encode, ogg mux, libvpx-vp9 decode); it is
  licensed GPLv3-or-later and ships as a separate unmodified executable next to
  the app (the GPL text ships as `licenses/ffmpeg-LICENSE.txt`). The hash is in
  `fetch-ffmpeg-windows.sh`. BtbN prunes autobuild releases (the last 14 daily
  builds plus the last build of each month are kept), so the pinned tag can
  disappear from upstream. To cover that, the release workflow's `mirror-ffmpeg`
  job keeps the binary zip mirrored to this repository's `deps-ffmpeg` release:
  on every run it uploads the pinned zip unless the asset is already there, and
  `fetch-ffmpeg-windows.sh` falls back to that mirror automatically when the
  BtbN download fails. The `publish` job additionally re-attaches the exact
  FFmpeg sources and BtbN build scripts to each app release for GPL
  correspondence.
