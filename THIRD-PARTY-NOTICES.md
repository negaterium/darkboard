# Third-party notices

Darkboard's own code is licensed under the GNU General Public License, version 3 only. See [LICENSE](LICENSE). Third-party components retain their respective licenses and copyright notices.

Darkboard uses [Slint](https://slint.dev/) 1.19.0, copyright SixtyFPS GmbH and its contributors. This distribution uses Slint under its `GPL-3.0-only` option. The in-app **Preferences → About Darkboard** section includes the upstream Slint attribution widget.

Slint bundles Inter, copyright 2020 The Inter Project Authors. Inter remains separately licensed under the SIL Open Font License 1.1 with reserved font names; see [Inter-OFL.txt](licenses/Inter-OFL.txt). Darkboard's own icon resources are stored in `assets/`; `scripts/generate-app-icon.ps1` generates the Windows icon from the Darkboard window SVG. The ROG theme is a color palette, not a bundle of ASUS artwork.

The Windows release archive includes `third-party-licenses/DEPENDENCIES.tsv`, an inventory from Cargo's locked Windows x64 dependency resolution, and the accompanying notices supplied by the crates. This inventory is not a list of only the crates linked into the executable; it includes build dependencies and packages in the resolved graph. The matching source archive includes the original vendored crate sources, their license files and notices, and the build and packaging scripts. Dependencies and their versions are locked in `Cargo.lock`.

Windows, companion applications and optional services such as AI providers remain separate products. They are not bundled with Darkboard and may have their own terms or charges.
