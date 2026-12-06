# Darkboard

Darkboard is a native Windows x64 dashboard for system telemetry, weather, media, utilities, AI integrations, and home-lab services, built in Rust with the [Slint](https://slint.dev) UI toolkit. This source snapshot corresponds to version 0.1.0-beta.19, which is published as a pre-release.

![Darkboard dashboard with system vitals, Home Lab status, weather outlook, and now-playing media](assets/screenshots/dashboard-overview.png)

*The dashboard: CPU, GPU, memory, and storage vitals, a Home Lab reachability summary, the local weather outlook, and now-playing media on one high-contrast screen.*

## Get Darkboard

- **Prebuilt package** — the [v0.1.0-beta.19 pre-release](https://github.com/negaterium/darkboard/releases/tag/v0.1.0-beta.19) contains a portable Windows x64 ZIP, a vendored source tarball, and SHA-256 sidecars. Verify the archive checksum, then follow the [Windows installation guide](docs/beta-installation.md). See the [project releases](https://github.com/negaterium/darkboard/releases) for all published artifacts.
- **From source** — on Windows x64, install Rust through rustup, the MSVC C++ build tools, and a Windows SDK with `rc.exe`. The repository pins the Rust toolchain and target in `rust-toolchain.toml`. From the repository root, run:

  ```powershell
  cargo run --locked
  ```

  The default build includes the Slint software renderer, Windows home-platform support, and local AI. For the full set of live integrations, run `.\scripts\build-beta.ps1` in PowerShell. The packaged executable runs without Rust or the build tools.

## A tour

> **Note:** Screenshots are anonymized for privacy: private LAN addresses appear as example loopback endpoints (`127.0.0.1`), and precise weather coordinates are removed.

### Hardware monitor

![Hardware page with activity history, top processes, network throughput, and storage details](assets/screenshots/hardware-monitor.png)

*Per-resource activity history, top processes by CPU and memory, network throughput, and per-drive storage and graphics telemetry.*

### Weather

![Weather page with current conditions, twelve-hour outlook, and five-day forecast](assets/screenshots/weather-forecast.png)

*Current conditions, a twelve-hour outlook, readings at a glance, and a five-day forecast for your saved location. Location search requires internet access in the full build.*

### AI chat

![AI chat page with conversation list, streaming answer, and provider controls](assets/screenshots/ai-chat.png)

*Chat with any OpenAI-compatible server — the header shows the active provider and endpoint — with optional web search, read-only tools, and image or file attachments.*

### Preferences

![Dashboard with the preferences panel open over it](assets/screenshots/preferences.png)

*Theme and accent, search provider and URL template, thermal alert limits, text size, and dock customization — with settings export and import for moving between PCs.*

## Connect optional services

- **AI** - Start an OpenAI-compatible server, then save its API base URL and model ID in the Local provider settings. For Ollama the default URL is `http://127.0.0.1:11434/v1`. For Codex or GitHub Copilot, use the full build and sign in with the corresponding CLI.
- **Home Lab** - Add your own service endpoints on the Home Lab page or import an inventory using the [example JSON](docs/migration/home-lab-config.example.json).
- **Weather and media** - In the full build, search for a weather location with internet access and play media in an app that publishes a Windows media session.

See the [installation guide](docs/beta-installation.md) for downloader and sensor requirements, and the [release instructions](docs/releasing.md) for packaging the binary and matching source.

## License

Darkboard is licensed under [GNU GPL version 3 only](LICENSE). See [third-party notices](THIRD-PARTY-NOTICES.md) and `licenses/` for dependency notices.