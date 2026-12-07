[CmdletBinding()]
param(
    [string]$OutputDirectory = "dist"
)

$ErrorActionPreference = "Stop"
$ProjectRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $ProjectRoot
try {
    $Manifest = [System.IO.File]::ReadAllText((Join-Path $ProjectRoot "Cargo.toml"))
    $VersionMatch = [regex]::Match($Manifest, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $VersionMatch.Success) {
        throw "Could not read the package version from Cargo.toml"
    }
    $Version = $VersionMatch.Groups[1].Value
    $Target = "x86_64-pc-windows-msvc"
    $Features = @(
        "renderer-software",
        "home-platform",
        "ai-local",
        "ai-voice",
        "telemetry-live",
        "gpu-adapters-live",
        "process-live",
        "io-live",
        "drive-live",
        "weather-live",
        "media-live",
        "lab-live",
        "shell-live",
        "hook-live",
        "codex-live",
        "copilot-live"
    )
    $FeatureArgument = $Features -join ","

    & cargo build --locked --release --no-default-features --features $FeatureArgument --target $Target --bin darkboard-poc
    if ($LASTEXITCODE -ne 0) {
        throw "The beta release build failed with exit code $LASTEXITCODE"
    }

    if ([System.IO.Path]::IsPathRooted($OutputDirectory)) {
        $OutputRoot = [System.IO.Path]::GetFullPath($OutputDirectory)
    } else {
        $OutputRoot = [System.IO.Path]::GetFullPath((Join-Path $ProjectRoot $OutputDirectory))
    }
    New-Item -ItemType Directory -Path $OutputRoot -Force | Out-Null
    $PackageName = "Darkboard-$Version-win-x64"
    $PackageDirectory = [System.IO.Path]::GetFullPath((Join-Path $OutputRoot $PackageName))
    $OutputRootFull = [System.IO.Path]::GetFullPath($OutputRoot).TrimEnd([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar)
    if ([System.IO.Path]::GetDirectoryName($PackageDirectory).TrimEnd([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar) -ne $OutputRootFull) {
        throw "The package directory must be a direct child of the output directory."
    }
    if (Test-Path -LiteralPath $PackageDirectory) {
        Remove-Item -LiteralPath $PackageDirectory -Recurse -Force
    }
    New-Item -ItemType Directory -Path $PackageDirectory -Force | Out-Null

    $CargoTargetRoot = if ([string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
        Join-Path $ProjectRoot "target"
    } elseif ([System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
        [System.IO.Path]::GetFullPath($env:CARGO_TARGET_DIR)
    } else {
        [System.IO.Path]::GetFullPath((Join-Path $ProjectRoot $env:CARGO_TARGET_DIR))
    }
    $BuiltExecutable = Join-Path $CargoTargetRoot "$Target\release\darkboard-poc.exe"
    $PackagedExecutable = Join-Path $PackageDirectory "Darkboard.exe"
    Copy-Item -LiteralPath $BuiltExecutable -Destination $PackagedExecutable -Force
    Copy-Item -LiteralPath (Join-Path $ProjectRoot 'LICENSE'), (Join-Path $ProjectRoot 'THIRD-PARTY-NOTICES.md') -Destination $PackageDirectory
    Copy-Item -LiteralPath (Join-Path $ProjectRoot 'licenses') -Destination $PackageDirectory -Recurse
    & (Join-Path $PSScriptRoot 'collect-third-party-notices.ps1') -OutputDirectory $PackageDirectory -Target $Target -Features $FeatureArgument
    Copy-Item -LiteralPath (Join-Path $ProjectRoot "docs\beta-installation.md") -Destination (Join-Path $PackageDirectory "INSTALL.md") -Force
    Copy-Item -LiteralPath (Join-Path $ProjectRoot "docs\migration\home-lab-config.example.json") -Destination (Join-Path $PackageDirectory "home-lab-config.example.json") -Force

    $Revision = 'unavailable'
    $SourceState = 'working tree snapshot; inspect repository state'
    $ArchiveRevision = Join-Path $ProjectRoot 'SOURCE-REVISION.txt'
    if (-not (Test-Path -LiteralPath (Join-Path $ProjectRoot '.git')) -and (Test-Path -LiteralPath $ArchiveRevision -PathType Leaf)) {
        $Revision = (Get-Content -Raw -LiteralPath $ArchiveRevision).Trim()
        if ($Revision -notmatch '^[0-9a-f]{40}$') { throw 'Invalid SOURCE-REVISION.txt.' }
        $SourceState = 'source archive; local modifications not checked'
    } elseif (Test-Path -LiteralPath (Join-Path $ProjectRoot '.git')) {
        $Revision = (& git rev-parse --verify HEAD 2>$null | Out-String).Trim()
        if ($LASTEXITCODE -ne 0 -or -not $Revision) { throw 'Could not read the source revision.' }
        $Status = (& git status --porcelain --untracked-files=no 2>$null | Out-String).Trim()
        $UntrackedInputs = (& git ls-files --others --exclude-standard -- src ui Cargo.toml Cargo.lock build.rs assets/darkboard-window.svg assets/darkboard-app.ico resources/darkboard-app.rc 2>$null | Out-String).Trim()
        if ($LASTEXITCODE -eq 0) {
            if (-not [string]::IsNullOrWhiteSpace($Status)) {
                $SourceState = "tracked source is modified"
            } elseif (-not [string]::IsNullOrWhiteSpace($UntrackedInputs)) {
                $SourceState = "untracked build inputs are present"
            } else {
                $SourceState = "committed build inputs; unrelated untracked files excluded"
            }
        } else {
            $SourceState = "working tree state could not be read"
        }
    }

    $ExecutableHash = (Get-FileHash -LiteralPath $PackagedExecutable -Algorithm SHA256).Hash
    $RustcVersionOutput = & rustc -Vv
    if ($LASTEXITCODE -ne 0) {
        throw "Could not read the Rust toolchain version; rustc exited with code $LASTEXITCODE"
    }
    $ToolchainVersion = $RustcVersionOutput | Select-Object -First 1
    $BuildInfo = @"
Product: Darkboard
Version: $Version
Target: $Target
Profile: release
Renderer: software
Features: $FeatureArgument
Source revision: $Revision
Source state: $SourceState
Toolchain: $ToolchainVersion
Runtime packaging: one executable; Windows system DLLs; statically linked C runtime
Executable SHA-256: $ExecutableHash
"@
    [System.IO.File]::WriteAllText((Join-Path $PackageDirectory "BUILD-INFO.txt"), $BuildInfo, (New-Object System.Text.UTF8Encoding($false)))
    [System.IO.File]::WriteAllText((Join-Path $PackageDirectory "SHA256SUMS.txt"), "$ExecutableHash  Darkboard.exe`n", (New-Object System.Text.UTF8Encoding($false)))

    $ZipPath = Join-Path $OutputRoot "$PackageName.zip"
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    $PackageFiles = @(
        (Join-Path $PackageDirectory "Darkboard.exe"),
        (Join-Path $PackageDirectory "INSTALL.md"),
        (Join-Path $PackageDirectory "home-lab-config.example.json"),
        (Join-Path $PackageDirectory "BUILD-INFO.txt"),
        (Join-Path $PackageDirectory "SHA256SUMS.txt"),
        (Join-Path $PackageDirectory 'LICENSE'),
        (Join-Path $PackageDirectory 'THIRD-PARTY-NOTICES.md'),
        (Join-Path $PackageDirectory 'third-party-licenses'),
        (Join-Path $PackageDirectory 'licenses')
    )
    # Some crates publish notices with Unix-epoch timestamps; ZIP starts at 1980.
    $zipEpoch = [datetime]::new(1980, 1, 2)
    Get-ChildItem -LiteralPath $PackageDirectory -Recurse -Force | Where-Object {
        $_.LastWriteTime -lt $zipEpoch
    } | ForEach-Object { $_.LastWriteTime = $zipEpoch }
    Compress-Archive -LiteralPath $PackageFiles -DestinationPath $ZipPath -Force
    $ZipHash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash
    [System.IO.File]::WriteAllText("$ZipPath.sha256", "$ZipHash  $PackageName.zip`n", (New-Object System.Text.UTF8Encoding($false)))

    Write-Output "Package folder: $PackageDirectory"
    Write-Output "Zip: $ZipPath"
    Write-Output "Zip SHA-256: $ZipHash"
    Write-Output "Executable SHA-256: $ExecutableHash"
} finally {
    Pop-Location
}
