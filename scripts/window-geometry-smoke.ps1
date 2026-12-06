param(
    [string]$Executable = "dist\darkboard-poc-telemetry-live.exe",
    [int]$WarmupSeconds = 2,
    [string]$Output = "docs\migration\window-geometry-smoke.json"
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

if (-not ("DarkboardGeometryNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardGeometryNative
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
        throw "Dashboard did not expose a native window within 15 seconds."
    }

    Start-Sleep -Seconds $WarmupSeconds
    # PowerShell itself may be system-DPI aware, which would virtualize GetWindowRect and
    # GetMonitorInfoW coordinates. Query geometry from a per-monitor-v2 aware thread so the
    # report reflects the same coordinate space as the Rust window.
    [void][DarkboardGeometryNative]::SetThreadDpiAwarenessContext([DarkboardGeometryNative]::PerMonitorV2)
    $process.Refresh()
    $handle = $process.MainWindowHandle
    $window = [DarkboardGeometryNative+Rect]::new()
    $monitor = [DarkboardGeometryNative]::MonitorFromWindow($handle, 2)
    $info = [DarkboardGeometryNative+MonitorInfo]::new()
    $info.CbSize = [Runtime.InteropServices.Marshal]::SizeOf($info)
    if (-not [DarkboardGeometryNative]::GetWindowRect($handle, [ref]$window)) {
        throw "GetWindowRect failed."
    }
    if ($monitor -eq [IntPtr]::Zero -or -not [DarkboardGeometryNative]::GetMonitorInfoW($monitor, [ref]$info)) {
        throw "Monitor/work-area lookup failed."
    }

    $intersects = $window.Right -gt $info.Work.Left -and
        $window.Left -lt $info.Work.Right -and
        $window.Bottom -gt $info.Work.Top -and
        $window.Top -lt $info.Work.Bottom
    $dpi = [DarkboardGeometryNative]::GetDpiForWindow($handle)
    if (-not $intersects) {
        throw "Window does not intersect its nearest monitor work area."
    }
    if ($dpi -eq 0) {
        throw "GetDpiForWindow returned zero."
    }

    $report = [pscustomobject]@{
        Executable = $Executable
        ProcessResponding = $process.Responding
        Visible = [DarkboardGeometryNative]::IsWindowVisible($handle)
        ProbeDpiAwareness = "per-monitor-v2"
        Dpi = $dpi
        WindowRect = $window
        MonitorRect = $info.Monitor
        WorkAreaRect = $info.Work
        IntersectsWorkArea = $intersects
    }
}
finally {
    if ($process -and -not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
        $process.WaitForExit()
    }
}

$outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 5
