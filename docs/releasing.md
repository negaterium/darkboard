# Releasing Darkboard

Darkboard is a free and open-source project, licensed under GNU GPL version 3 only, without a purchase or subscription. See [LICENSE](../LICENSE) and [third-party notices](../THIRD-PARTY-NOTICES.md). Optional integrations and services are distributed separately and may have their own terms or charges.

## Prepare a Windows x64 prerelease

1. Build and test a committed revision on Windows x64 with the pinned Rust toolchain and the 15-feature software renderer build used by `scripts/build-beta.ps1` (including `copilot-live`). Do not use `--all-features`: renderer features are mutually exclusive. Do not use live AI services for automated checks. Run packaged checks with a fresh `LOCALAPPDATA`, unique `USERNAME`, and explicitly disabled provider executables. The Copilot-enabled package may perform its bounded CLI availability probe at startup; it must not authenticate or send a prompt without an explicit user action.
2. Run `./scripts/build-beta.ps1 -OutputDirectory dist/release` and `./scripts/build-source-release.ps1 -OutputDirectory dist/release` from the same clean tracked revision. The source tarball includes the build/packaging scripts, lockfile, and dependency sources and notices. Historical acceptance reports, Git history, local captures, credentials, and local settings are not release assets.
3. Verify the ZIP and tarball against their SHA-256 sidecars. Extract the ZIP, verify `SHA256SUMS.txt`, and check that `BUILD-INFO.txt` and the source archive's `SOURCE-REVISION.txt` identify the same commit. Smoke-test the extracted build, including **Preferences → About Darkboard**. The Windows ZIP includes `LICENSE` and the dependency notices.
4. Tag that exact commit. Attach the ZIP, its sidecar, the matching source tarball, and its sidecar to the GitHub prerelease. GitHub's auto-generated source archive does not include the vendored crate sources. Make the matching source available to everyone who can download the binary. State what was actually tested and disclose that unsigned binaries may trigger SmartScreen.

## Build from the matching source archive

Extract the `.tar.gz`, then run `cargo build --offline --locked` from its root for the default development feature set. For the full Windows binary and ZIP, run `./scripts/build-beta.ps1` from the same directory. The source archive configures Cargo to use its bundled `vendor/` directory. Install the pinned Rust toolchain and the Windows/MSVC build tools separately; they are not bundled. `SOURCE-REVISION.txt` records the original tagged revision even without a `.git` directory.

## Before making the repository public

The private prerelease is separate from opening the repository to everyone. Audit the full Git history and old release assets for personal details, paths, network endpoints, private drafts, credentials, and any third-party material. Replace machine-specific defaults without changing saved choices. Verify fresh Windows and upgrade behavior, and document supported Windows versions and any unsigned-build warnings. Do not change repository visibility until those checks are complete and the maintainer approves.
