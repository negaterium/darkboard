[CmdletBinding()]
param([string]$OutputDirectory = 'dist')

$ErrorActionPreference = 'Stop'
$ProjectRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$windowsTar = Join-Path $env:SystemRoot 'System32/tar.exe'
if (-not (Test-Path -LiteralPath $windowsTar -PathType Leaf)) { throw 'Windows tar.exe is required.' }
Push-Location $ProjectRoot
try {
    $revision = (& git rev-parse --verify HEAD | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'No committed revision found.' }
    $status = & git status --porcelain --untracked-files=no
    if ($LASTEXITCODE -ne 0 -or $status) { throw 'Source releases require a clean tracked tree.' }
    $manifest = & git show "${revision}:Cargo.toml" | Out-String
    $version = [regex]::Match($manifest, '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
    if (-not $version) { throw 'Could not read the committed package version.' }

    $outputRoot = New-Item -ItemType Directory -Path $OutputDirectory -Force
    $name = "Darkboard-$version-source"
    $archive = Join-Path $outputRoot.FullName "$name.tar.gz"
    if (Test-Path -LiteralPath $archive) { throw "Source archive already exists: $archive" }
    $temp = Join-Path ([IO.Path]::GetTempPath()) "db-src-$([Guid]::NewGuid().ToString('N').Substring(0, 10))"
    $source = Join-Path $temp $name
    New-Item -ItemType Directory -Path $source | Out-Null
    try {
        $gitArchive = Join-Path $temp 'tracked.tar'
        # Include build inputs and release docs, not old local acceptance reports or Git history.
        & git archive --format=tar "--output=$gitArchive" $revision -- .cargo .gitignore Cargo.toml Cargo.lock rust-toolchain.toml build.rs LICENSE THIRD-PARTY-NOTICES.md licenses README.md assets resources scripts src ui docs/beta-installation.md docs/releasing.md docs/migration/home-lab-config.example.json
        if ($LASTEXITCODE -ne 0) { throw 'Could not archive the committed source.' }
        & $windowsTar -xf $gitArchive -C $source
        if ($LASTEXITCODE -ne 0) { throw 'Could not extract the committed source.' }
        Remove-Item -LiteralPath $gitArchive
        Set-Content -LiteralPath (Join-Path $source 'SOURCE-REVISION.txt') -Value $revision -Encoding ascii

        Push-Location $source
        try {
            $vendorConfig = & cargo vendor --locked --versioned-dirs vendor
            if ($LASTEXITCODE -ne 0 -or -not ($vendorConfig -match 'directory = "vendor"')) { throw 'Vendoring the locked sources failed.' }
            $config = Join-Path $source '.cargo/config.toml'
            if (Select-String -LiteralPath $config -Pattern '^\s*\[source\.' -Quiet) { throw 'Existing Cargo source overrides require review.' }
            Add-Content -LiteralPath $config -Value (@('') + $vendorConfig) -Encoding ascii
            & cargo metadata --locked --offline --format-version 1 | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'The packaged vendor directory could not resolve the lockfile offline.' }
        } finally { Pop-Location }

        $partial = "$archive.partial"
        try {
            & $windowsTar -czf $partial -C $temp $name
            if ($LASTEXITCODE -ne 0) { throw 'Could not compress the source archive.' }
            Move-Item -LiteralPath $partial -Destination $archive
        } finally {
            if (Test-Path -LiteralPath $partial) { Remove-Item -LiteralPath $partial }
        }
        $hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
        Set-Content -LiteralPath "$archive.sha256" -Value "$hash  $name.tar.gz" -Encoding ascii
        Write-Output "Source archive: $archive"
        Write-Output "Source revision: $revision"
        Write-Output "Source SHA-256: $hash"
    } finally {
        Remove-Item -LiteralPath $temp -Recurse -Force
    }
} finally { Pop-Location }
