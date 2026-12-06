[CmdletBinding()]
param(
    [string[]]$Executable = @(
        "dist\darkboard-poc-telemetry-live.exe",
        "dist\darkboard-poc-telemetry-gpu.exe"
    ),
    [ValidateRange(1, 30)]
    [int]$WarmupSeconds = 2,
    [string]$Output = "docs\migration\environment-matrix.json"
)

$ErrorActionPreference = "Stop"

if (-not ("DarkboardEnvironmentMatrixNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardEnvironmentMatrixNative
{
    [StructLayout(LayoutKind.Sequential)]
    public struct Rect
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MonitorInfo
    {
        public int CbSize;
        public Rect Monitor;
        public Rect Work;
        public int Flags;
    }

    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr handle, out Rect rect);

    [DllImport("user32.dll")]
    public static extern IntPtr MonitorFromWindow(IntPtr handle, uint flags);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern bool GetMonitorInfoW(IntPtr monitor, ref MonitorInfo info);

    [DllImport("user32.dll")]
    public static extern uint GetDpiForWindow(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);

    public static readonly IntPtr PerMonitorV2 = new IntPtr(-4);
}
"@
}

[void][DarkboardEnvironmentMatrixNative]::SetThreadDpiAwarenessContext([DarkboardEnvironmentMatrixNative]::PerMonitorV2)
Add-Type -AssemblyName System.Windows.Forms
$screens = @([System.Windows.Forms.Screen]::AllScreens | ForEach-Object {
    [pscustomobject]@{
        DeviceName = $_.DeviceName
        Primary = $_.Primary
        Bounds = [pscustomobject]@{
            Left = $_.Bounds.Left
            Top = $_.Bounds.Top
            Right = $_.Bounds.Right
            Bottom = $_.Bounds.Bottom
        }
        WorkingArea = [pscustomobject]@{
            Left = $_.WorkingArea.Left
            Top = $_.WorkingArea.Top
            Right = $_.WorkingArea.Right
            Bottom = $_.WorkingArea.Bottom
        }
    }
})
$powerPlan = (powercfg /getactivescheme 2>&1 | Out-String).Trim()
$cases = @()

foreach ($relativePath in $Executable) {
    $executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $relativePath))
    if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
        throw "Executable not found: $executablePath"
    }

    $process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
    try {
        $deadline = (Get-Date).AddSeconds(15)
        do {
            Start-Sleep -Milliseconds 100
            $process.Refresh()
            if ($process.HasExited) {
                throw "Dashboard exited before exposing a window (exit code $($process.ExitCode))."
            }
        } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)

        if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
            throw "Dashboard did not expose a native window within 15 seconds: $relativePath"
        }

        Start-Sleep -Seconds $WarmupSeconds
        [void][DarkboardEnvironmentMatrixNative]::SetThreadDpiAwarenessContext([DarkboardEnvironmentMatrixNative]::PerMonitorV2)
        $process.Refresh()
        $handle = $process.MainWindowHandle
        $window = [DarkboardEnvironmentMatrixNative+Rect]::new()
        $monitor = [DarkboardEnvironmentMatrixNative]::MonitorFromWindow($handle, 2)
        $info = [DarkboardEnvironmentMatrixNative+MonitorInfo]::new()
        $info.CbSize = [Runtime.InteropServices.Marshal]::SizeOf($info)
        if (-not [DarkboardEnvironmentMatrixNative]::GetWindowRect($handle, [ref]$window)) {
            throw "GetWindowRect failed: $relativePath"
        }
        if ($monitor -eq [IntPtr]::Zero -or -not [DarkboardEnvironmentMatrixNative]::GetMonitorInfoW($monitor, [ref]$info)) {
            throw "Monitor/work-area lookup failed: $relativePath"
        }

        $cases += [pscustomobject]@{
            Executable = $relativePath
            ProcessResponding = $process.Responding
            Visible = [DarkboardEnvironmentMatrixNative]::IsWindowVisible($handle)
            Dpi = [DarkboardEnvironmentMatrixNative]::GetDpiForWindow($handle)
            WindowRect = [pscustomobject]@{ Left = $window.Left; Top = $window.Top; Right = $window.Right; Bottom = $window.Bottom }
            MonitorRect = [pscustomobject]@{ Left = $info.Monitor.Left; Top = $info.Monitor.Top; Right = $info.Monitor.Right; Bottom = $info.Monitor.Bottom }
            WorkAreaRect = [pscustomobject]@{ Left = $info.Work.Left; Top = $info.Work.Top; Right = $info.Work.Right; Bottom = $info.Work.Bottom }
            WorkingSetMiB = [math]::Round($process.WorkingSet64 / 1MB, 2)
            PrivateMiB = [math]::Round($process.PrivateMemorySize64 / 1MB, 2)
        }
    }
    finally {
        if ($process -and -not $process.HasExited) {
            Stop-Process -Id $process.Id -Force
            $process.WaitForExit()
        }
    }
}

$report = [pscustomobject]@{
    CapturedAtUtc = (Get-Date).ToUniversalTime().ToString("o")
    ProbeDpiAwareness = "per-monitor-v2"
    ActivePowerScheme = $powerPlan
    Screens = $screens
    Cases = $cases
}
$outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 8
