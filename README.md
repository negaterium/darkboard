# Darkboard

Darkboard is a native Windows x64 dashboard for system telemetry, weather, media, utilities, AI integrations, and home-lab services. This source snapshot is a candidate for version 0.1.0-beta.19. See the [project releases](https://github.com/negaterium/darkboard/releases) for published artifacts.

## Build and run

On Windows x64, install Rust through rustup, the MSVC C++ build tools, and a Windows SDK with `rc.exe`. The repository pins the Rust toolchain and target in `rust-toolchain.toml`. From the repository root, run:

```powershell
cargo run --locked
```

The default build includes the Slint software renderer, Windows home-platform support, and local AI. For the full set of live integrations, run `.\scripts\build-beta.ps1` in PowerShell, then follow the [Windows installation guide](docs/beta-installation.md). The packaged executable runs without Rust or the build tools.

## Connect optional services

- **AI** - Start an OpenAI-compatible server, then save its API base URL and model ID in the Local provider settings. For Ollama the default URL is `http://127.0.0.1:11434/v1`. For Codex or GitHub Copilot, use the full build and sign in with the corresponding CLI.
- **Home Lab** - Add your own service endpoints on the Home Lab page or import an inventory using the [example JSON](docs/migration/home-lab-config.example.json).
- **Weather and media** - In the full build, search for a weather location with internet access and play media in an app that publishes a Windows media session.

See the [installation guide](docs/beta-installation.md) for downloader and sensor requirements, and the [release instructions](docs/releasing.md) for packaging the binary and matching source.

## License

Darkboard is licensed under [GNU GPL version 3 only](LICENSE). See [third-party notices](THIRD-PARTY-NOTICES.md) and `licenses/` for dependency notices.
