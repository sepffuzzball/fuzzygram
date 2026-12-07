# Third-party notices

Fuzzygram is distributed under the MIT OR Apache-2.0 license. It bundles or
links the following third-party components. The corresponding source for the
copyleft components is available at the source links below; for the
GPL-licensed FFmpeg build the exact sources are additionally attached to each
release as the `ffmpeg-sources.tar.gz` and `ffmpeg-build-scripts.tar.gz`
assets.

## Fuzzygram

- License: MIT OR Apache-2.0
- Source: https://github.com/sepffuzzball/fuzzygram

## TDLib

TDLib is used as a shared library, loaded at runtime (libtdjson).

- Component: TDLib
- License: Boost Software License 1.0
- Revision: 1b9efe84d6e9a2e2f6eadeeea32b0726d2b8c25d
- Source: https://github.com/tdlib/td
- Correspondence of source: https://github.com/tdlib/td (at the revision above)

## NTgCalls

NTgCalls is used as a shared library, loaded at runtime (libntgcalls / ntgcalls.dll).

- Component: NTgCalls
- Version: 3.0.7
- License: GNU Lesser General Public License v3.0 (LGPL-3.0)
- Source: https://github.com/pytgcalls/ntgcalls/tree/v3.0.7
- The official prebuilt binary is shipped unmodified. It is dynamically loaded,
  and users may replace it by swapping the library file or by setting the
  FUZZYGRAM_NTGCALLS environment variable to an absolute path.
- Correspondence of source: https://github.com/pytgcalls/ntgcalls/tree/v3.0.7

## FFmpeg (Windows installer only)

FFmpeg is shipped as separate, unmodified executables (ffmpeg.exe / ffprobe.exe)
only in the Windows installer. Linux packages use the distribution's ffmpeg
binary as a declared dependency. The executables are used as separate programs
invoked by the app, and are distributed unmodified.

- Component: FFmpeg
- Version: n9.1-10-g918444b930 (FFmpeg commit 918444b930d1a89176b21e131d013d26c53748c9)
- Build: BtbN FFmpeg-Builds, tag autobuild-2026-12-04-12-45
- Asset: ffmpeg-n9.1-10-g918444b930-win64-gpl-9.1.zip
- License: GNU General Public License version 3 or later (GPLv3-or-later). The
  build is configured `--enable-gpl --enable-version3`, which makes the
  combined work licensable under "GPL version 3 or later"; the shipped
  `ffmpeg-LICENSE.txt` is the GPLv3 text and applies to the binaries as
  distributed. Fuzzygram itself remains MIT OR Apache-2.0: it invokes ffmpeg
  as a separate unmodified executable and does not link FFmpeg code.
- Source: https://github.com/FFmpeg/FFmpeg (exact revision
  918444b930d1a89176b21e131d013d26c53748c9, attached to each release as the
  `ffmpeg-sources.tar.gz` asset)
- Build scripts: https://github.com/BtbN/FFmpeg-Builds (snapshot commit
  451e14d68f79cb7aa7916ff7f50961fc306ffb1f behind tag autobuild-2026-12-04-12-45,
  attached to each release as the `ffmpeg-build-scripts.tar.gz` asset)
- Correspondence of source: the two release assets above carry the exact
  FFmpeg revision and build-script snapshot behind the shipped binaries.
