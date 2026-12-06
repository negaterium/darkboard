[CmdletBinding()]
param(
    [string]$Executable = "dist\darkboard-poc-hook-live.exe",
    [int]$WarmupSeconds = 2,
    [string]$Output = "docs\migration\cursor-placement-smoke.json",
    [switch]$RequirePlacement
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName System.Windows.Forms

if (-not ("DarkboardCursorPlacementNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardCursorPlacementNative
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
    public static extern bool GetWindowRect(IntPtr handle, out Rect rect);

    [DllImport("user32.dll")]
    public static extern IntPtr MonitorFromWindow(IntPtr handle, uint flags);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern bool GetMonitorInfoW(IntPtr monitor, ref MonitorInfo info);

    [DllImport("user32.dll")]
    public static extern bool GetCursorPos(out Point point);

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool SetCursorPos(int x, int y);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr handle, int command);

    [DllImport("kernel32.dll")]
    public static extern uint GetCurrentThreadId();

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr handle, IntPtr processId);

    [DllImport("user32.dll")]
    public static extern bool AttachThreadInput(uint sourceThread, uint targetThread, bool attach);

    [DllImport("user32.dll")]
    public static extern IntPtr SetFocus(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);

    public static readonly IntPtr PerMonitorV2 = new IntPtr(-4);

    public static void Activate(IntPtr handle)
    {
        uint currentThread = GetCurrentThreadId();
        IntPtr foreground = GetForegroundWindow();
        uint foregroundThread = GetWindowThreadProcessId(foreground, IntPtr.Zero);
        bool attached = foregroundThread != 0 && foregroundThread != currentThread &&
            AttachThreadInput(currentThread, foregroundThread, true);
        ShowWindow(handle, 9);
        SetForegroundWindow(handle);
        SetFocus(handle);
        if (attached)
        {
            AttachThreadInput(currentThread, foregroundThread, false);
        }
    }

    [DllImport("user32.dll")]
    private static extern void keybd_event(byte virtualKey, byte scanCode, uint flags, UIntPtr extraInfo);

    [DllImport("user32.dll")]
    private static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extraInfo);

    [StructLayout(LayoutKind.Sequential)]
    public struct Point
    {
        public int X;
        public int Y;
    }

    public static uint SendShiftMiddle()
    {
        const uint mouseMiddleDown = 0x20;
        const uint mouseMiddleUp = 0x40;
        const uint keyUp = 0x0002;
        const byte leftShift = 0xA0;
        keybd_event(leftShift, 0, 0, UIntPtr.Zero);
        mouse_event(mouseMiddleDown, 0, 0, 0, UIntPtr.Zero);
        mouse_event(mouseMiddleUp, 0, 0, 0, UIntPtr.Zero);
        keybd_event(leftShift, 0, keyUp, UIntPtr.Zero);
        return 4;
    }
}
"@
}

function Convert-NativeRect($rect) {
    [pscustomobject]@{
        Left = $rect.Left
        Top = $rect.Top
        Right = $rect.Right
        Bottom = $rect.Bottom
        Width = $rect.Right - $rect.Left
        Height = $rect.Bottom - $rect.Top
    }
}

function Read-SharedText([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) {
        return ""
    }
    $stream = [System.IO.File]::Open(
        $Path,
        [System.IO.FileMode]::Open,
        [System.IO.FileAccess]::Read,
        [System.IO.FileShare]::ReadWrite
    )
    $reader = [System.IO.StreamReader]::new($stream)
    try {
        return $reader.ReadToEnd()
    }
    finally {
        $reader.Dispose()
        $stream.Dispose()
    }
}

function Get-WindowMonitor([IntPtr]$handle) {
    $monitor = [DarkboardCursorPlacementNative]::MonitorFromWindow($handle, 2)
    if ($monitor -eq [IntPtr]::Zero) {
        throw "MonitorFromWindow failed."
    }
    $info = [DarkboardCursorPlacementNative+MonitorInfo]::new()
    $info.CbSize = [Runtime.InteropServices.Marshal]::SizeOf($info)
    if (-not [DarkboardCursorPlacementNative]::GetMonitorInfoW($monitor, [ref]$info)) {
        throw "GetMonitorInfoW failed."
    }
    return Convert-NativeRect $info.Monitor
}

$logPrefix = "darkboard-cursor-placement-$([Guid]::NewGuid().ToString('N'))"
$stdoutPath = Join-Path ([System.IO.Path]::GetTempPath()) "$logPrefix.out.log"
$stderrPath = Join-Path ([System.IO.Path]::GetTempPath()) "$logPrefix.err.log"
$process = $null
$report = $null

try {
    # Keep monitor coordinates in the same space as the per-monitor-v2 Rust window.
    [void][DarkboardCursorPlacementNative]::SetThreadDpiAwarenessContext(
        [DarkboardCursorPlacementNative]::PerMonitorV2
    )
    $secondary = [System.Windows.Forms.Screen]::AllScreens |
        Where-Object { -not $_.Primary } |
        Select-Object -First 1
    if ($null -eq $secondary) {
        $report = [pscustomobject]@{
            Executable = $Executable
            Skipped = $true
            SkipReason = "No secondary monitor is available."
        }
        if ($RequirePlacement) {
            throw $report.SkipReason
        }
        $outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
        New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
        $report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $outputPath -Encoding utf8
        $report | ConvertTo-Json -Depth 8
        return
    }
    $targetMonitor = [pscustomobject]@{
        Left = $secondary.Bounds.Left
        Top = $secondary.Bounds.Top
        Right = $secondary.Bounds.Right
        Bottom = $secondary.Bounds.Bottom
        Width = $secondary.Bounds.Width
        Height = $secondary.Bounds.Height
        Primary = $secondary.Primary
        DeviceName = $secondary.DeviceName
    }
    $targetPointX = [int](($secondary.WorkingArea.Left + $secondary.WorkingArea.Right) / 2)
    $targetPointY = [int](($secondary.WorkingArea.Top + $secondary.WorkingArea.Bottom) / 2)

    $process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) `
        -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath -PassThru
    $deadline = (Get-Date).AddSeconds(15)
    $handle = [IntPtr]::Zero
    do {
        Start-Sleep -Milliseconds 100
        $process.Refresh()
        if ($process.HasExited) {
            throw "Hook-live executable exited before startup (exit code $($process.ExitCode))."
        }
        $candidate = $process.MainWindowHandle
        if ($candidate -ne [IntPtr]::Zero) {
            $candidateRect = [DarkboardCursorPlacementNative+Rect]::new()
            if ([DarkboardCursorPlacementNative]::GetWindowRect($candidate, [ref]$candidateRect) -and
                ($candidateRect.Right - $candidateRect.Left) -gt 200 -and
                ($candidateRect.Bottom - $candidateRect.Top) -gt 200) {
                $handle = $candidate
            }
        }
    } while ($handle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
    if ($handle -eq [IntPtr]::Zero) {
        throw "Hook-live executable did not expose a dashboard-sized native window within 15 seconds."
    }

    Start-Sleep -Seconds $WarmupSeconds
    $preErrorText = Read-SharedText $stderrPath
    $preHookSkipped = $preErrorText -match "global shortcut disabled on thread desktop '([^']+)'"
    if ($preHookSkipped) {
        $report = [pscustomobject]@{
            Executable = $Executable
            Skipped = $true
            SkipReason = "Global shortcut is intentionally disabled on the hook thread is attached to a non-Default desktop."
            HookSkipped = $true
            Error = $preErrorText
        }
        if ($RequirePlacement) {
            throw $report.SkipReason
        }
        $outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
        New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
        $report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $outputPath -Encoding utf8
        $report | ConvertTo-Json -Depth 8
        return
    }
    $initialWindow = [DarkboardCursorPlacementNative+Rect]::new()
    if (-not [DarkboardCursorPlacementNative]::GetWindowRect($handle, [ref]$initialWindow)) {
        throw "GetWindowRect failed before placement."
    }
    $initialMonitor = Get-WindowMonitor $handle
    [void][DarkboardCursorPlacementNative]::ShowWindow($handle, 9)
    [DarkboardCursorPlacementNative]::Activate($handle)
    Start-Sleep -Milliseconds 150
    $cursorSet = $false
    for ($attempt = 1; $attempt -le 5; $attempt++) {
        if ([DarkboardCursorPlacementNative]::SetCursorPos($targetPointX, $targetPointY)) {
            $cursorSet = $true
            break
        }
        Start-Sleep -Milliseconds 100
    }
    if (-not $cursorSet) {
        $lastError = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
        throw "SetCursorPos failed for secondary monitor target ($targetPointX,$targetPointY), Win32 error $lastError."
    }
    Start-Sleep -Milliseconds 150
    $cursor = [DarkboardCursorPlacementNative+Point]::new()
    if (-not [DarkboardCursorPlacementNative]::GetCursorPos([ref]$cursor)) {
        throw "GetCursorPos failed after target placement."
    }
    # Moving the pointer across monitors can coincide with a foreground arbitration edge on
    # managed desktops. Reassert the dashboard as foreground immediately before the synthetic
    # chord so the same input path as the baseline hook smoke is exercised.
    [DarkboardCursorPlacementNative]::Activate($handle)
    Start-Sleep -Milliseconds 150
    $sent = [DarkboardCursorPlacementNative]::SendShiftMiddle()
    Start-Sleep -Milliseconds 750
    $process.Refresh()
    $afterWindow = [DarkboardCursorPlacementNative+Rect]::new()
    if (-not [DarkboardCursorPlacementNative]::GetWindowRect($handle, [ref]$afterWindow)) {
        throw "GetWindowRect failed after placement."
    }
    $afterMonitor = Get-WindowMonitor $handle
    $outputText = Read-SharedText $stdoutPath
    $errorText = Read-SharedText $stderrPath
    $hookSkipped = $errorText -match "global shortcut disabled on thread desktop '([^']+)'"
    $targetMatches = $afterMonitor.Left -eq $targetMonitor.Left -and
        $afterMonitor.Top -eq $targetMonitor.Top -and
        $afterMonitor.Right -eq $targetMonitor.Right -and
        $afterMonitor.Bottom -eq $targetMonitor.Bottom
    $report = [pscustomobject]@{
        Executable = $Executable
        Skipped = $false
        TargetMonitor = $targetMonitor
        TargetCursor = [pscustomobject]@{ X = $targetPointX; Y = $targetPointY }
        ObservedCursor = [pscustomobject]@{ X = $cursor.X; Y = $cursor.Y }
        InitialWindowRect = Convert-NativeRect $initialWindow
        InitialMonitor = $initialMonitor
        AfterWindowRect = Convert-NativeRect $afterWindow
        AfterMonitor = $afterMonitor
        WindowMovedMonitor = -not (
            $initialMonitor.Left -eq $afterMonitor.Left -and
            $initialMonitor.Top -eq $afterMonitor.Top -and
            $initialMonitor.Right -eq $afterMonitor.Right -and
            $initialMonitor.Bottom -eq $afterMonitor.Bottom
        )
        TargetMonitorMatched = $targetMatches
        ShortcutInputEventsSent = $sent
        HookSkipped = $hookSkipped
        ProcessResponding = $process.Responding
        Output = $outputText
        Error = $errorText
    }
    $skipAccepted = $hookSkipped -and -not $RequirePlacement
    if ((-not $targetMatches -or -not $process.Responding -or $sent -ne 4) -and -not $skipAccepted) {
        throw "Cursor placement smoke failed: $($report | ConvertTo-Json -Compress)"
    }
    if ($skipAccepted) {
        Write-Warning "Cursor placement skipped because the current input desktop is not Default."
    }
}
finally {
    if ($process -and -not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
        $process.WaitForExit()
    }
    Remove-Item -LiteralPath $stdoutPath,$stderrPath -Force -ErrorAction SilentlyContinue
}

$outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 8
