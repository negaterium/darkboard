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
        Name = 'software-telemetry'
        Backend = 'winit-software'
        BuildArgs = @('--features', 'telemetry-live')
        Artifact = 'darkboard-poc-software-telemetry.exe'
    },
    [PSCustomObject]@{
        Name = 'femtovg-telemetry'
        Backend = 'winit-femtovg'
        BuildArgs = @('--no-default-features', '--features', 'renderer-femtovg,telemetry-live')
        Artifact = 'darkboard-poc-femtovg-telemetry.exe'
    },
    [PSCustomObject]@{
        Name = 'software-gpu'
        Backend = 'winit-software'
        BuildArgs = @('--features', 'telemetry-live,gpu-adapters-live')
        Artifact = 'darkboard-poc-software-gpu.exe'
    },
    [PSCustomObject]@{
        Name = 'femtovg-gpu'
        Backend = 'winit-femtovg'
        BuildArgs = @('--no-default-features', '--features', 'renderer-femtovg,telemetry-live,gpu-adapters-live')
        Artifact = 'darkboard-poc-femtovg-gpu.exe'
    }
)

New-Item -ItemType Directory -Path $distRoot, $reportRoot -Force | Out-Null
$results = @()

try {
    foreach ($variant in $variants) {
        $buildArgs = @('+stable', 'build', '--release', '--locked') + $variant.BuildArgs
        Write-Host "Building $($variant.Name)..."
        & cargo @buildArgs
        if ($LASTEXITCODE -ne 0) {
            throw "The $($variant.Name) build failed with exit code $LASTEXITCODE."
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
            $samples = @()
            $previousCpu = $null
            $previousAt = $null
            foreach ($second in 1..$SampleSeconds) {
                $current = Get-Process -Id $process.Id -ErrorAction SilentlyContinue
                if ($null -eq $current) {
                    break
                }
                $current.Refresh()
                $sampleAt = [DateTime]::UtcNow
                $cpuPercent = $null
                if ($null -ne $previousCpu) {
                    $wallSeconds = ($sampleAt - $previousAt).TotalSeconds
                    if ($wallSeconds -gt 0) {
                        $cpuPercent = [math]::Round((($current.TotalProcessorTime.TotalSeconds - $previousCpu) / $wallSeconds) * 100, 3)
                    }
                }
                $samples += [PSCustomObject]@{
                    Second = $second
                    WorkingSetMiB = [math]::Round($current.WorkingSet64 / 1MB, 2)
                    PrivateMiB = [math]::Round($current.PrivateMemorySize64 / 1MB, 2)
                    CpuPercent = $cpuPercent
                    Responding = $current.Responding
                }
                $previousCpu = $current.TotalProcessorTime.TotalSeconds
                $previousAt = $sampleAt
                Start-Sleep -Seconds 1
            }

            $cpuSamples = @($samples | Where-Object { $null -ne $_.CpuPercent } | ForEach-Object { [double]$_.CpuPercent })
            $lastSample = $samples | Select-Object -Last 1
            $results += [PSCustomObject]@{
                Renderer = $variant.Name
                Backend = $variant.Backend
                Features = ($variant.BuildArgs -join ' ')
                Artifact = $artifactPath
                ArtifactBytes = (Get-Item -LiteralPath $artifactPath).Length
                Pid = $process.Id
                Samples = $samples.Count
                Responding = if ($lastSample) { $lastSample.Responding } else { $false }
                WorkingSetMiB = if ($lastSample) { $lastSample.WorkingSetMiB } else { $null }
                PrivateMiB = if ($lastSample) { $lastSample.PrivateMiB } else { $null }
                CpuAvgPercent = if ($cpuSamples.Count -gt 0) { [math]::Round(($cpuSamples | Measure-Object -Average).Average, 3) } else { $null }
                CpuMaxPercent = if ($cpuSamples.Count -gt 0) { [math]::Round(($cpuSamples | Measure-Object -Maximum).Maximum, 3) } else { $null }
                SampleDetails = $samples
            }
        }
        finally {
            $current = Get-Process -Id $process.Id -ErrorAction SilentlyContinue
            if ($null -ne $current) {
                Stop-Process -Id $process.Id -Force
            }
        }
    }
}
finally {
    if ($null -eq $previousBackend) {
        Remove-Item -LiteralPath Env:SLINT_BACKEND -ErrorAction SilentlyContinue
    }
    else {
        [Environment]::SetEnvironmentVariable('SLINT_BACKEND', $previousBackend, 'Process')
    }
}

$reportPath = Join-Path $reportRoot 'renderer-matrix.json'
$results | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $reportPath -Encoding utf8
$results | Select-Object Renderer,ArtifactBytes,Samples,Responding,WorkingSetMiB,PrivateMiB,CpuAvgPercent,CpuMaxPercent | Format-Table -AutoSize
Write-Host "Report: $reportPath"
