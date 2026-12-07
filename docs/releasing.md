# Releasing

The release path is built around the committed
[release workflow](../.github/workflows/release.yml) and the packaging scripts in
`packaging/`. It builds TDLib (cached), the app, and the Debian, Arch and
Windows installers, installs each package and runs `fuzzygram --self-check`, and
on a `v*` tag publishes a GitHub Release. macOS is not built yet; see the
Distribution item in [roadmap.md](roadmap.md).

## One-time setup

- Create a dedicated Telegram API pair (api_id / api_hash) for Fuzzygram at
  <https://core.telegram.org/api/obtaining_api_id>.
- Add repository secrets `FUZZYGRAM_API_ID` and `FUZZYGRAM_API_HASH`.
- The build compiles these into the binary via `FUZZYGRAM_BUILD_API_ID` /
  `FUZZYGRAM_BUILD_API_HASH` (the CI sets them at the job level), so an installed
  app needs no sign-in fields. The values are baked into the executable and can
  therefore be extracted from a shipped binary; anyone with the release assets
  can reuse this pair.

## Per release

1. Bump the `version` in `Cargo.toml` to the intended `X.Y.Z` and commit it on
   `main`.
2. Run the workflow by `workflow_dispatch` from the Actions tab first. This runs
   the same builds and smoke tests without publishing; check the artifacts and
   the three smoke reports (`smoke-debian-report`, `smoke-arch-report`,
   `smoke-windows-report`) look right. The API secrets may be omitted on a
   dispatch - if they are, the artifacts get a `-nocreds` suffix.
3. When the dispatch run is clean, create a tag `vX.Y.Z` on the commit you want
   to release and push it: `git tag vX.Y.Z && git push origin vX.Y.Z`. The tag
   must be on a commit that is an ancestor of `origin/main`. Pushing the tag
   triggers the `push: tags: ['v*']` path; `publish` runs, creates a draft
   release, uploads the assets, and then un-drafts it.

## What the workflow verifies

The `meta` job resolves the version from `Cargo.toml` and checks, before any
build:

- the tag is a plain `vMAJOR.MINOR.PATCH` (regex `^v[0-9]+\.[0-9]+\.[0-9]+$`);
- the tag equals `v<version from Cargo.toml>`;
- the tagged commit is an ancestor of `origin/main`;
- the `FUZZYGRAM_API_ID` and `FUZZYGRAM_API_HASH` secrets are non-empty (only
  for a tag run; a dispatch may omit them and gets `-nocreds`).

The `publish` job (tag only) then:

- downloads exactly the three packages (Debian, Arch, Windows);
- fails if any of the three is missing, or if there are not exactly three files
  in the download directory;
- writes and prints `SHA256SUMS` for the three;
- fails if a release already exists for the tag ("delete the draft and rerun");
- creates a draft release with `--verify-tag` and uploads all four assets (the
  three packages plus `SHA256SUMS`);
- un-drafts the release only after all uploads succeed.

The smoke jobs install each package and run `fuzzygram --self-check`; on a tag
run they also require the report to contain `api_credentials: baked`.

## Rerun policy

`concurrency` is scoped per `github.ref` and `cancel-in-progress` is false, so a
run for a given tag or ref completes or fails cleanly and is never cancelled by a
newer run. To retry a publish after a failure, delete the draft release (the
workflow refuses to publish over an existing release) and rerun the job or the
workflow. No assets need manual cleanup; the run rewrites `SHA256SUMS`.

## Bumping pinned inputs

- TDLib: change `TDLIB_COMMIT` in `.github/workflows/release.yml`, the pinned
  checkout in `docs/tdlib-testing.md`, and the revision in
  `packaging/licenses/THIRD_PARTY_NOTICES.md`. The TDLib cache key includes the
  commit, so a new commit rebuilds.
- NTgCalls: change the `release_tag`, asset, and `sha256sums` in
  `packaging/scripts/fetch-ntgcalls.sh`, and the version in
  `packaging/licenses/THIRD_PARTY_NOTICES.md`.
- FFmpeg (Windows): change the `release_tag`, asset, and `sha256sums` in
  `packaging/scripts/fetch-ffmpeg-windows.sh`, the build/asset/version text in
  `packaging/licenses/THIRD_PARTY_NOTICES.md`, and (if the FFmpeg or BtbN
  commit moved) the `ffmpeg_commit` / `btbn_commit` shas plus their
  `ffmpeg_sha` / `btbn_sha` checksum pins in the `publish` job of
  `.github/workflows/release.yml` (the release must re-attach matching
  `ffmpeg-sources.tar.gz` / `ffmpeg-build-scripts.tar.gz`). The release
  workflow's `mirror-ffmpeg` job uploads the new zip asset to the `deps-ffmpeg`
  mirror release automatically on the next run.

## Known limits

- The Windows installer and the app are unsigned; SmartScreen warns.
- There is no macOS build or installer yet.
- The Windows build steps (vcpkg TDLib static build, VC/UCRT runtime staging,
  Inno Setup, and the Windows smoke) and the Arch/Windows package builders can
  only be verified by a real CI run; they are not exercised by the local
  unit/script tests.
