# Third-party notices

Fuzzygram is distributed under the MIT OR Apache-2.0 license. It bundles or
links the following third-party components. The corresponding source for the
copyleft (LGPL) components is available at the source links below.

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
binary as a declared dependency.

- Component: FFmpeg
- Build: BtbN FFmpeg-Builds, tag autobuild-2026-12-04-12-45
- Asset: ffmpeg-n8.1.4-3-gdda796fddf-win64-lgpl-8.1.zip
- FFmpeg version string: n8.1.4-3-gdda796fddf
- License: GNU Lesser General Public License (LGPL) build
- Source: https://github.com/FFmpeg/FFmpeg
- Build scripts: https://github.com/BtbN/FFmpeg-Builds/tree/autobuild-2026-12-04-12-45
- Correspondence of source: https://github.com/FFmpeg/FFmpeg and
  https://github.com/BtbN/FFmpeg-Builds/tree/autobuild-2026-12-04-12-45
