param(
    [string]$Executable = "target\x86_64-pc-windows-msvc\release\darkboard-poc.exe",
    [int]$WarmupSeconds = 2,
    [string]$Output = "docs\migration\hook-live-smoke.json",
    [switch]$RequireInteractiveInput
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

if (-not ("DarkboardSyntheticInput" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardSyntheticInput
{
    [StructLayout(LayoutKind.Sequential)]
    private struct Point { public int X, Y; }

    private const uint MouseMiddleDown = 0x20;
    private const uint MouseMiddleUp = 0x40;
    private const uint KeyUp = 0x0002;
    private const byte LeftShift = 0xA0;

    [DllImport("user32.dll")]
    private static extern void keybd_event(byte virtualKey, byte scanCode, uint flags, UIntPtr extraInfo);

    [DllImport("user32.dll")]
    private static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extraInfo);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr handle);

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    private static extern bool GetCursorPos(out Point point);

    [DllImport("user32.dll")]
    private static extern IntPtr WindowFromPoint(Point point);

    [DllImport("user32.dll")]
    private static extern IntPtr GetAncestor(IntPtr window, uint flags);

    public static uint SendMiddleClick(IntPtr target, bool withShift)
    {
        const uint RootWindow = 2;
        Point point;
        if (target == IntPtr.Zero || GetForegroundWindow() != target || !GetCursorPos(out point) ||
            GetAncestor(WindowFromPoint(point), RootWindow) != target)
        {
            return 0;
        }

        uint count = 0;
        if (withShift)
        {
            keybd_event(LeftShift, 0, 0, UIntPtr.Zero);
            count++;
        }
        mouse_event(MouseMiddleDown, 0, 0, 0, UIntPtr.Zero);
        count++;
        mouse_event(MouseMiddleUp, 0, 0, 0, UIntPtr.Zero);
        count++;
        if (withShift)
        {
            keybd_event(LeftShift, 0, KeyUp, UIntPtr.Zero);
            count++;
        }
        return count;
    }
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

$logPrefix = "darkboard-hook-live-$([Guid]::NewGuid().ToString('N'))"
$stdoutPath = Join-Path ([System.IO.Path]::GetTempPath()) "$logPrefix.out.log"
$stderrPath = Join-Path ([System.IO.Path]::GetTempPath()) "$logPrefix.err.log"
$process = $null

try {
    $process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) `
        -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath -PassThru
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $process.Refresh()
        if ($process.HasExited) {
            throw "Hook-live executable exited before startup (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "Hook-live executable did not expose a native window within 15 seconds."
    }

    Start-Sleep -Seconds $WarmupSeconds
    $process.Refresh()
    $targetWindow = $process.MainWindowHandle
    [void][DarkboardSyntheticInput]::SetForegroundWindow($targetWindow)
    Start-Sleep -Milliseconds 150

    $ordinarySent = [DarkboardSyntheticInput]::SendMiddleClick($targetWindow, $false)
    Start-Sleep -Milliseconds 300
    $beforeShortcut = "$(Read-SharedText $stdoutPath)`n$(Read-SharedText $stderrPath)"
    $ordinaryToggleCount = ([regex]::Matches($beforeShortcut, "shortcut visibility toggle received")).Count

    $shortcutSent = if ($ordinarySent -eq 2) { [DarkboardSyntheticInput]::SendMiddleClick($targetWindow, $true) } else { 0 }
    Start-Sleep -Milliseconds 500
    $outputText = Read-SharedText $stdoutPath
    $errorText = Read-SharedText $stderrPath
    $logText = "$outputText`n$errorText"
    $toggleCount = ([regex]::Matches($logText, "shortcut visibility toggle received")).Count
    $interactiveInputObserved = $ordinarySent -eq 2 -and $shortcutSent -eq 4 -and $toggleCount -eq 1
    $secureDesktopSkipped = $errorText -match "global shortcut disabled on thread desktop '([^']+)'"
    $skipReason = if ($secureDesktopSkipped) {
        "Global shortcut is intentionally disabled on the hook thread is attached to a non-Default desktop."
    } else {
        $null
    }
    $process.Refresh()
    $report = [pscustomobject]@{
        Executable = $Executable
        OrdinaryInputEventsSent = $ordinarySent
        ShortcutInputEventsSent = $shortcutSent
        OrdinaryToggleCount = $ordinaryToggleCount
        ToggleCountAfterShortcut = $toggleCount
        HookEnabled = $logText -match "shortcut hook enabled"
        HookSkipped = $secureDesktopSkipped
        SkipReason = $skipReason
        InteractiveInputObserved = $interactiveInputObserved
        InteractiveInputStatus = if ($interactiveInputObserved) { "observed" } else { "not-observed-in-current-session" }
        ProcessResponding = $process.Responding
        Output = $outputText
        Error = $errorText
    }
    $skipAccepted = $secureDesktopSkipped -and -not $RequireInteractiveInput
    if ((-not $report.HookEnabled -and -not $skipAccepted) -or
        $ordinaryToggleCount -ne 0 -or
        $toggleCount -gt 1 -or
        -not $report.ProcessResponding -or
        ($RequireInteractiveInput -and -not $interactiveInputObserved)) {
        throw "Hook-live smoke failed: $($report | ConvertTo-Json -Compress)"
    }
    if ($skipAccepted) {
        Write-Warning "Hook-live smoke skipped interactive assertions because the current input desktop is not Default."
    }
    if (-not $interactiveInputObserved) {
        Write-Warning "Synthetic input was not observed. Run with -RequireInteractiveInput and keep the dashboard under the pointer on an interactive desktop."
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
$report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 5
