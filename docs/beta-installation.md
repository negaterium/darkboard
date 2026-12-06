# Install Darkboard on Windows x64

This guide applies to the 0.1.0-beta.19 candidate built by `scripts/build-beta.ps1`. The package contains a portable Windows x64 executable, license notices, and a sample Home Lab inventory.

## Verify and launch

Get the ZIP and its matching SHA-256 sidecar from the same trusted distributor. In PowerShell, open the folder containing both files and run:

```powershell
$zip = 'Darkboard-0.1.0-beta.19-win-x64.zip'
$expected = ((Get-Content -LiteralPath "$zip.sha256" -Raw).Trim() -split '\s+')[0]
if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $expected) {
    throw 'Archive checksum mismatch. Obtain a fresh copy before continuing.'
}
$folder = Join-Path $env:LOCALAPPDATA 'Programs\Darkboard-0.1.0-beta.19'
Expand-Archive -LiteralPath $zip -DestinationPath $folder
```

Open the extracted folder and launch `Darkboard.exe` as your normal Windows user. The executable uses Windows system DLLs and a statically linked C runtime. An unsigned build may trigger a Windows SmartScreen prompt. The package records its build details in `BUILD-INFO.txt` and the executable checksum in `SHA256SUMS.txt`.

## Set up optional features

| Feature | Setup |
| --- | --- |
| Local AI | Start Ollama, LM Studio, or another OpenAI-compatible model server. In the Local provider settings, enter its API base URL and model ID, save, and check the connection indicator. Web search is optional and uses SearXNG or Brave Search. |
| Codex and GitHub Copilot | Install and sign in with the corresponding CLI under the Windows account that runs Darkboard. The full beta build includes both adapters. For a Copilot CLI outside PATH, set `DARKBOARD_COPILOT_EXECUTABLE` to its executable or shim. |
| Home Lab | A new profile starts with an empty inventory. Add services on the Home Lab page or import a JSON inventory based on the packaged `home-lab-config.example.json`. |
| Weather and media | Search for and save a location for Open-Meteo forecasts. To display playback, use a player that publishes a Windows media session. Player support determines which controls are available. |
| Temperatures | Available readings depend on the hardware and sensor providers, such as HWiNFO, MSI Afterburner, or the NVIDIA driver. |
| YouTube downloads | Install `yt-dlp` on PATH and Node.js at `C:\Program Files\nodejs\node.exe`. Make `ffmpeg` available for audio conversion and video merging. |

## Settings, updates, and removal

Settings and feature data live under `%LOCALAPPDATA%\Darkboard`. To transfer settings, use Preferences export/import. Transfer the Home Lab inventory separately through the Home Lab page and enter protected API keys again on the destination PC.

Choose a stable folder before enabling Autostart. To update, quit Darkboard from the tray before replacing the package. If moving or removing the executable, disable Autostart first. To uninstall, delete the extracted package folder. Delete the local data folder separately only if you intend to erase settings and history.
