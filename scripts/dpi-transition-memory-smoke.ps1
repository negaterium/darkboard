[CmdletBinding()]
param(
    [string]$Executable = "dist\darkboard-poc-hook-live.exe",
    [int]$WarmupSeconds = 5,
    [int]$SettledSeconds = 10,
    [int]$SeriesSamples = 0,
    [int]$SeriesIntervalMilliseconds = 1000,
    [string]$Output = "docs\migration\dpi-transition-memory-smoke.json"
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}
if ($SeriesSamples -lt 0 -or $SeriesIntervalMilliseconds -lt 250) {
    throw "SeriesSamples must be non-negative and SeriesIntervalMilliseconds must be at least 250."
}

Add-Type -AssemblyName System.Windows.Forms
if (-not ("DarkboardDpiTransitionNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardDpiTransitionNative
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
    public struct Point
    {
        public int X;
        public int Y;
    }

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr handle, out Rect rect);

    [DllImport("user32.dll")]
    public static extern uint GetDpiForWindow(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool SetCursorPos(int x, int y);

    [DllImport("user32.dll")]
    public static extern bool GetCursorPos(out Point point);

    [DllImport("user32.dll")]
    public static extern bool SetWindowPos(IntPtr handle, IntPtr insertAfter, int x, int y, int width, int height, uint flags);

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
    private static extern void keybd_event(byte virtualKey, byte scanCode, uint flags, UIntPtr extraInfo);

    [DllImport("user32.dll")]
    private static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extraInfo);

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

function Get-Sample([string]$Phase, [System.Diagnostics.Process]$TargetProcess, [IntPtr]$Handle) {
    $TargetProcess.Refresh()
    $rect = [DarkboardDpiTransitionNative+Rect]::new()
    if (-not [DarkboardDpiTransitionNative]::GetWindowRect($Handle, [ref]$rect)) {
        throw "GetWindowRect failed for phase '$Phase'."
    }
    [pscustomobject]@{
        Phase = $Phase
        WorkingSetMiB = [math]::Round($TargetProcess.WorkingSet64 / 1MB, 2)
        PrivateMiB = [math]::Round($TargetProcess.PrivateMemorySize64 / 1MB, 2)
        Dpi = [DarkboardDpiTransitionNative]::GetDpiForWindow($Handle)
        WindowRect = Convert-NativeRect $rect
        Responding = $TargetProcess.Responding
    }
}

function Get-MemorySample([string]$Phase, [int]$Index, [System.Diagnostics.Process]$TargetProcess) {
    $TargetProcess.Refresh()
    [pscustomobject]@{
        Phase = $Phase
        Sample = $Index
        WorkingSetMiB = [math]::Round($TargetProcess.WorkingSet64 / 1MB, 2)
        PrivateMiB = [math]::Round($TargetProcess.PrivateMemorySize64 / 1MB, 2)
    }
}

[void][DarkboardDpiTransitionNative]::SetThreadDpiAwarenessContext(
    [DarkboardDpiTransitionNative]::PerMonitorV2
)
$screens = @([System.Windows.Forms.Screen]::AllScreens)
$primary = $screens | Where-Object { $_.Primary } | Select-Object -First 1
$secondary = $screens | Where-Object { -not $_.Primary } | Select-Object -First 1
if ($null -eq $primary -or $null -eq $secondary) {
    throw "The DPI transition smoke needs both a primary and secondary monitor."
}

$process = $null
$samples = [System.Collections.Generic.List[object]]::new()
try {
    $process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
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
            $candidateRect = [DarkboardDpiTransitionNative+Rect]::new()
            if ([DarkboardDpiTransitionNative]::GetWindowRect($candidate, [ref]$candidateRect) -and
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
    $samples.Add((Get-Sample -Phase "primary-before" -TargetProcess $process -Handle $handle))

    foreach ($target in @($secondary, $primary, $secondary)) {
        $currentRect = [DarkboardDpiTransitionNative+Rect]::new()
        if (-not [DarkboardDpiTransitionNative]::GetWindowRect($handle, [ref]$currentRect)) {
            throw "GetWindowRect failed before moving to $($target.DeviceName)."
        }
        $currentWidth = $currentRect.Right - $currentRect.Left
        $currentHeight = $currentRect.Bottom - $currentRect.Top
        $x = [int](($target.WorkingArea.Left + $target.WorkingArea.Right - $currentWidth) / 2)
        $y = [int](($target.WorkingArea.Top + $target.WorkingArea.Bottom - $currentHeight) / 2)
        $swpNoZOrder = 0x0004
        $swpNoActivate = 0x0010
        if (-not [DarkboardDpiTransitionNative]::SetWindowPos(
            $handle,
            [IntPtr]::Zero,
            $x,
            $y,
            $currentWidth,
            $currentHeight,
            $swpNoZOrder -bor $swpNoActivate
        )) {
            throw "SetWindowPos failed for $($target.DeviceName)."
        }
        Start-Sleep -Seconds $SettledSeconds
        $phase = if ($target.Primary) { "primary-return" } else { "secondary-transition" }
        $samples.Add((Get-Sample -Phase $phase -TargetProcess $process -Handle $handle))
        if (-not $target.Primary -and $SeriesSamples -gt 0 -and $samples.Count -eq 2) {
            for ($index = 1; $index -le $SeriesSamples; $index++) {
                Start-Sleep -Milliseconds $SeriesIntervalMilliseconds
                $samples.Add((Get-MemorySample -Phase "secondary-series" -Index $index -TargetProcess $process))
            }
        }
    }

    $report = [pscustomobject]@{
        Executable = $Executable
        WarmupSeconds = $WarmupSeconds
        SettledSeconds = $SettledSeconds
        SeriesSamples = $SeriesSamples
        SeriesIntervalMilliseconds = $SeriesIntervalMilliseconds
        Primary = $primary.DeviceName
        Secondary = $secondary.DeviceName
        Samples = $samples
        PrivateMiBPeak = ($samples | Measure-Object -Property PrivateMiB -Maximum).Maximum
        PrivateMiBAfterFinalSecondary = ($samples | Where-Object { $_.Phase -eq "secondary-transition" } | Select-Object -Last 1).PrivateMiB
        AllResponsive = @($samples | Where-Object {
            $_.PSObject.Properties.Name -contains "Responding" -and -not $_.Responding
        }).Count -eq 0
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
$report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 8
