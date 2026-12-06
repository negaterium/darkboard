param(
    [string]$Executable = "target\x86_64-pc-windows-msvc\debug\darkboard-poc.exe",
    [int]$WarmupSeconds = 2,
    [string]$Output = "docs\migration\shell-live-smoke.json"
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

if (-not ("DarkboardForeground" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardForeground
{
    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();
}
"@
}

function Read-SharedText([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) {
        return ""
    }
    $stream = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    $reader = [System.IO.StreamReader]::new($stream)
    try {
        return $reader.ReadToEnd()
    }
    finally {
        $reader.Dispose()
        $stream.Dispose()
    }
}

$logPrefix = "darkboard-shell-live-$([Guid]::NewGuid().ToString('N'))"
$stdoutPath = Join-Path ([System.IO.Path]::GetTempPath()) "$logPrefix.out.log"
$stderrPath = Join-Path ([System.IO.Path]::GetTempPath()) "$logPrefix.err.log"
$primary = $null

try {
    $primary = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) `
        -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath -PassThru
    Start-Sleep -Seconds $WarmupSeconds
    $secondary = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru -Wait
    Start-Sleep -Milliseconds 500
    $primary.Refresh()

    $outputText = Read-SharedText $stdoutPath
    $errorText = Read-SharedText $stderrPath
    $logText = "$outputText`n$errorText"
    $foregroundHandle = [DarkboardForeground]::GetForegroundWindow()
    $report = [pscustomobject]@{
        PrimaryExited = $primary.HasExited
        PrimaryResponding = $primary.Responding
        SecondaryExitCode = $secondary.ExitCode
        ActivationReceived = $logText -match "activation received"
        ForegroundHandle = $foregroundHandle.ToInt64()
        PrimaryWindowHandle = $primary.MainWindowHandle.ToInt64()
        ForegroundActivated = $foregroundHandle -ne [IntPtr]::Zero -and $foregroundHandle -eq $primary.MainWindowHandle
        ForegroundRequestObserved = $logText -match "activation foreground requested="
        Output = $outputText
        Error = $errorText
    }
    if ($report.PrimaryExited -or -not $report.PrimaryResponding -or $report.SecondaryExitCode -ne 0 -or -not $report.ActivationReceived -or -not $report.ForegroundRequestObserved) {
        throw "Live shell smoke failed: $($report | ConvertTo-Json -Compress)"
    }
}
finally {
    if ($primary -and -not $primary.HasExited) {
        Stop-Process -Id $primary.Id -Force
        $primary.WaitForExit()
    }
    Remove-Item -LiteralPath $stdoutPath,$stderrPath -Force -ErrorAction SilentlyContinue
}

$outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 5
