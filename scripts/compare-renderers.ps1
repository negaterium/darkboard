[CmdletBinding()]
param(
    [ValidateRange(2, 60)]
    [int]$SampleSeconds = 5
)

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$releaseRoot = Join-Path $projectRoot 'target\x86_64-pc-windows-msvc\release'
$distRoot = Join-Path $projectRoot 'dist'
$reportRoot = Join-Path $projectRoot 'docs\migration'
$previousBackend = [Environment]::GetEnvironmentVariable('SLINT_BACKEND', 'Process')

$variants = @(
    [PSCustomObject]@{
        Name = 'software'
        Backend = 'winit-software'
        BuildArgs = @()
        Artifact = 'darkboard-poc-software.exe'
    },
    [PSCustomObject]@{
        Name = 'femtovg'
        Backend = 'winit-femtovg'
        BuildArgs = @('--no-default-features', '--features', 'renderer-femtovg')
        Artifact = 'darkboard-poc-femtovg.exe'
    }
)

New-Item -ItemType Directory -Path $distRoot, $reportRoot -Force | Out-Null
$results = foreach ($variant in $variants) {
    $buildArgs = @('+stable', 'build', '--release', '--locked') + $variant.BuildArgs
    Write-Host "Building $($variant.Name) renderer..."
    & cargo @buildArgs
    if ($LASTEXITCODE -ne 0) {
        throw "The $($variant.Name) renderer build failed with exit code $LASTEXITCODE."
    }

    $builtPath = Join-Path $releaseRoot 'darkboard-poc.exe'
    if (-not (Test-Path -LiteralPath $builtPath -PathType Leaf)) {
        throw "Release artifact was not created: $builtPath"
    }
    $artifactPath = Join-Path $distRoot $variant.Artifact
    Copy-Item -LiteralPath $builtPath -Destination $artifactPath -Force

    [Environment]::SetEnvironmentVariable('SLINT_BACKEND', $variant.Backend, 'Process')
    $process = Start-Process -FilePath $artifactPath -WorkingDirectory $distRoot -PassThru
    try {
        Start-Sleep -Seconds 2
        $process.Refresh()
        $samples = @()
        foreach ($second in 1..$SampleSeconds) {
            $current = Get-Process -Id $process.Id -ErrorAction SilentlyContinue
            if ($null -eq $current) {
                break
            }
            $current.Refresh()
            $samples += [PSCustomObject]@{
                Second = $second
                WorkingSetBytes = $current.WorkingSet64
                PrivateBytes = $current.PrivateMemorySize64
                Responding = $current.Responding
            }
            Start-Sleep -Seconds 1
        }
        $lastSample = $samples | Select-Object -Last 1
        [PSCustomObject]@{
            Renderer = $variant.Name
            Artifact = $artifactPath
            ArtifactBytes = (Get-Item -LiteralPath $artifactPath).Length
            Pid = $process.Id
            Samples = $samples.Count
            Responding = if ($lastSample) { $lastSample.Responding } else { $false }
            WorkingSetMiB = if ($lastSample) { [math]::Round($lastSample.WorkingSetBytes / 1MB, 2) } else { $null }
            PrivateMiB = if ($lastSample) { [math]::Round($lastSample.PrivateBytes / 1MB, 2) } else { $null }
        }
    }
    finally {
        $current = Get-Process -Id $process.Id -ErrorAction SilentlyContinue
        if ($null -ne $current) {
            Stop-Process -Id $process.Id -Force
        }
    }
}

if ($null -eq $previousBackend) {
    Remove-Item -LiteralPath Env:SLINT_BACKEND -ErrorAction SilentlyContinue
} else {
    [Environment]::SetEnvironmentVariable('SLINT_BACKEND', $previousBackend, 'Process')
}

$reportPath = Join-Path $reportRoot 'renderer-comparison.json'
$results | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $reportPath -Encoding utf8
$results | Format-Table -AutoSize
Write-Host "Report: $reportPath"
