param(
    [string]$Executable = "target\x86_64-pc-windows-msvc\release\darkboard-poc.exe",
    [int]$WarmupSeconds = 2,
    [int]$Samples = 3,
    [int]$IntervalMilliseconds = 1000,
    [string]$Output = "docs\migration\window-smoke.json"
)

$ErrorActionPreference = "Stop"

if ($Samples -lt 1) {
    throw "Samples must be at least 1."
}

$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

if (-not ("DarkboardNativeWindow" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardNativeWindow
{
    [StructLayout(LayoutKind.Sequential)]
    public struct Rect
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr handle, out Rect rect);
}
"@
}

$process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
$records = [System.Collections.Generic.List[object]]::new()

try {
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $process.Refresh()
        if ($process.HasExited) {
            throw "POC exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)

    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "POC did not expose a native window within 15 seconds."
    }

    Start-Sleep -Seconds $WarmupSeconds
    $previousCpuMs = $process.TotalProcessorTime.TotalMilliseconds
    $previousAt = [DateTime]::UtcNow

    for ($index = 0; $index -lt $Samples; $index++) {
        $process.Refresh()
        $sampledAt = [DateTime]::UtcNow
        $cpuMs = $process.TotalProcessorTime.TotalMilliseconds - $previousCpuMs
        $wallMs = ($sampledAt - $previousAt).TotalMilliseconds
        $cpuMsPerSecond = if ($wallMs -gt 0) { $cpuMs * 1000 / $wallMs } else { 0 }
        $rect = New-Object DarkboardNativeWindow+Rect
        $hasRect = [DarkboardNativeWindow]::GetWindowRect($process.MainWindowHandle, [ref]$rect)
        $records.Add([pscustomobject]@{
            Sample = $index + 1
            Responding = $process.Responding
            Visible = [DarkboardNativeWindow]::IsWindowVisible($process.MainWindowHandle)
            Width = if ($hasRect) { $rect.Right - $rect.Left } else { $null }
            Height = if ($hasRect) { $rect.Bottom - $rect.Top } else { $null }
            WorkingSetMiB = [math]::Round($process.WorkingSet64 / 1MB, 2)
            PrivateMiB = [math]::Round($process.PrivateMemorySize64 / 1MB, 2)
            CpuMsPerSecond = [math]::Round($cpuMsPerSecond, 3)
            CpuPercentOfOneCore = [math]::Round($cpuMsPerSecond / 10, 3)
        })
        $previousCpuMs = $process.TotalProcessorTime.TotalMilliseconds
        $previousAt = $sampledAt
        if ($index + 1 -lt $Samples) {
            Start-Sleep -Milliseconds $IntervalMilliseconds
        }
    }
}
finally {
    if (-not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
        $process.WaitForExit()
    }
}

$report = [pscustomobject]@{
    Executable = $Executable
    WarmupSeconds = $WarmupSeconds
    Samples = $records
}
$outputPath = if ([System.IO.Path]::IsPathRooted($Output)) { [System.IO.Path]::GetFullPath($Output) } else { [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output)) }
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 5
