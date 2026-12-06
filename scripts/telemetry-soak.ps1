param(
    [string]$Executable = "dist\darkboard-poc-telemetry-live.exe",
    [string]$Output = "docs\migration\telemetry-soak.json",
    [int]$WarmupSeconds = 5,
    [int]$VisibleSamples = 5,
    [int]$HiddenSettleSeconds = 2,
    [int]$HiddenSamples = 5,
    [int]$RecoverySamples = 5,
    [int]$IntervalMilliseconds = 1000,
    [switch]$MoveToSecondaryMonitor
)

$ErrorActionPreference = "Stop"
if ($VisibleSamples -lt 1 -or $HiddenSamples -lt 1 -or $RecoverySamples -lt 1) {
    throw "VisibleSamples, HiddenSamples, and RecoverySamples must be at least 1."
}
if ($IntervalMilliseconds -lt 250) {
    throw "IntervalMilliseconds must be at least 250."
}

$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
if ($MoveToSecondaryMonitor) {
    Add-Type -AssemblyName System.Windows.Forms
}

if (-not ("DarkboardTelemetrySoakNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardTelemetrySoakNative
{
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr handle, int command);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr handle, out Rect rect);

    [DllImport("user32.dll")]
    public static extern bool SetWindowPos(IntPtr handle, IntPtr insertAfter, int x, int y, int width, int height, uint flags);

    [DllImport("user32.dll")]
    public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);

    [StructLayout(LayoutKind.Sequential)]
    public struct Rect
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    public static readonly IntPtr PerMonitorV2 = new IntPtr(-4);
}
"@
}

function Get-UiNames {
    param(
        [int]$ProcessId,
        [IntPtr]$FallbackHandle = [IntPtr]::Zero
    )

    $root = $null
    if ($FallbackHandle -ne [IntPtr]::Zero) {
        try {
            $root = [System.Windows.Automation.AutomationElement]::FromHandle($FallbackHandle)
        } catch [System.Windows.Automation.ElementNotAvailableException] {
            $root = $null
        }
    }
    if ($null -eq $root) {
        $condition = [System.Windows.Automation.PropertyCondition]::new(
            [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
            $ProcessId
        )
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $condition
        )
    }
    if ($null -ne $root) {
        $all = $root.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        )
        $all | ForEach-Object { $_.Current.Name } | Where-Object { $_ }
    }
}

function Wait-ForFreshTelemetry {
    param(
        [System.Diagnostics.Process]$Process,
        [IntPtr]$FallbackHandle,
        [string]$Phase,
        [UInt64]$AfterSample = 0,
        [int]$TimeoutSeconds = 20
    )

    # GPU load may be unavailable. Require a real, advancing sample with fresh CPU data.
    $statusPattern = '\b(?<status>Live telemetry \u00B7 (?:fresh|stale|unavailable|malformed) \u00B7 generation [0-9]+ \u00B7 sample (?<sample>[0-9]+) \u00B7 CPU fresh)$'
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    do {
        if ($Process.HasExited) {
            throw "Live telemetry process exited $Phase (exit code $($Process.ExitCode))."
        }
        try {
            $names = @(Get-UiNames -ProcessId $Process.Id -FallbackHandle $FallbackHandle)
        } catch [System.Windows.Automation.ElementNotAvailableException] {
            $names = @()
        }
        foreach ($name in $names) {
            if ($name -match $statusPattern -and [UInt64]$Matches.sample -gt $AfterSample) {
                return [pscustomobject]@{
                    Status = $Matches.status
                    Sample = [UInt64]$Matches.sample
                }
            }
        }
        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $deadline)
    $Process.Refresh()
    throw "No fresh live telemetry sample newer than $AfterSample $Phase. ProcessAlive=$(-not $Process.HasExited) CachedWindowHandle=$FallbackHandle MainWindowHandle=$($Process.MainWindowHandle) NameCount=$($names.Count). Observed: $($names -join ' | ')"
}

$process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
$samples = [System.Collections.Generic.List[object]]::new()
$previousCpuMs = $null
$previousAt = $null

function Add-ResourceSample {
    param(
        [string]$Phase,
        [int]$Index,
        [System.Diagnostics.Process]$TargetProcess,
        [IntPtr]$WindowHandle
    )

    $TargetProcess.Refresh()
    $sampledAt = [DateTime]::UtcNow
    $cpuMs = if ($null -eq $script:previousCpuMs) {
        0
    } else {
        $TargetProcess.TotalProcessorTime.TotalMilliseconds - $script:previousCpuMs
    }
    $wallMs = if ($null -eq $script:previousAt) {
        0
    } else {
        ($sampledAt - $script:previousAt).TotalMilliseconds
    }
    $cpuMsPerSecond = if ($wallMs -gt 0) { $cpuMs * 1000 / $wallMs } else { 0 }
    $script:previousCpuMs = $TargetProcess.TotalProcessorTime.TotalMilliseconds
    $script:previousAt = $sampledAt
    $samples.Add([pscustomobject]@{
        Phase = $Phase
        Sample = $Index
        Responding = $TargetProcess.Responding
        Visible = [DarkboardTelemetrySoakNative]::IsWindowVisible($WindowHandle)
        WorkingSetMiB = [math]::Round($TargetProcess.WorkingSet64 / 1MB, 2)
        PrivateMiB = [math]::Round($TargetProcess.PrivateMemorySize64 / 1MB, 2)
        CpuMsPerSecond = [math]::Round($cpuMsPerSecond, 3)
        CpuPercentOfOneCore = [math]::Round($cpuMsPerSecond / 10, 3)
    })
}

try {
    $deadline = (Get-Date).AddSeconds(15)
    $windowHandle = [IntPtr]::Zero
    do {
        Start-Sleep -Milliseconds 100
        $process.Refresh()
        if ($process.HasExited) {
            throw "Telemetry-live dashboard exited before exposing a window (exit code $($process.ExitCode))."
        }
        $candidate = $process.MainWindowHandle
        if ($candidate -ne [IntPtr]::Zero) {
            $candidateRect = [DarkboardTelemetrySoakNative+Rect]::new()
            if ([DarkboardTelemetrySoakNative]::GetWindowRect($candidate, [ref]$candidateRect) -and
                ($candidateRect.Right - $candidateRect.Left) -gt 200 -and
                ($candidateRect.Bottom - $candidateRect.Top) -gt 200) {
                $windowHandle = $candidate
            }
        }
    } while ($windowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
    if ($windowHandle -eq [IntPtr]::Zero) {
        throw "Telemetry-live dashboard did not expose a dashboard-sized native window within 15 seconds."
    }

    $placement = $null
    if ($MoveToSecondaryMonitor) {
        [void][DarkboardTelemetrySoakNative]::SetThreadDpiAwarenessContext(
            [DarkboardTelemetrySoakNative]::PerMonitorV2
        )
        $secondary = [System.Windows.Forms.Screen]::AllScreens |
            Where-Object { -not $_.Primary } |
            Select-Object -First 1
        if ($null -eq $secondary) {
            throw "The requested secondary-monitor soak needs at least two displays."
        }
        $currentRect = [DarkboardTelemetrySoakNative+Rect]::new()
        if (-not [DarkboardTelemetrySoakNative]::GetWindowRect($windowHandle, [ref]$currentRect)) {
            throw "GetWindowRect failed before secondary-monitor placement."
        }
        $currentWidth = $currentRect.Right - $currentRect.Left
        $currentHeight = $currentRect.Bottom - $currentRect.Top
        $targetX = [int](($secondary.WorkingArea.Left + $secondary.WorkingArea.Right - $currentWidth) / 2)
        $targetY = [int](($secondary.WorkingArea.Top + $secondary.WorkingArea.Bottom - $currentHeight) / 2)
        $swpNoZOrder = 0x0004
        $swpNoActivate = 0x0010
        [void][DarkboardTelemetrySoakNative]::SetWindowPos(
            $windowHandle,
            [IntPtr]::Zero,
            $targetX,
            $targetY,
            $currentWidth,
            $currentHeight,
            $swpNoZOrder -bor $swpNoActivate
        )
        Start-Sleep -Milliseconds 500
        $afterRect = [DarkboardTelemetrySoakNative+Rect]::new()
        if (-not [DarkboardTelemetrySoakNative]::GetWindowRect($windowHandle, [ref]$afterRect)) {
            throw "GetWindowRect failed after secondary-monitor placement."
        }
        $placement = [pscustomobject]@{
            DeviceName = $secondary.DeviceName
            TargetWorkArea = [pscustomobject]@{
                Left = $secondary.WorkingArea.Left
                Top = $secondary.WorkingArea.Top
                Right = $secondary.WorkingArea.Right
                Bottom = $secondary.WorkingArea.Bottom
            }
            WindowRect = [pscustomobject]@{
                Left = $afterRect.Left
                Top = $afterRect.Top
                Right = $afterRect.Right
                Bottom = $afterRect.Bottom
            }
            IntersectsWorkArea = $afterRect.Right -gt $secondary.WorkingArea.Left -and
                $afterRect.Left -lt $secondary.WorkingArea.Right -and
                $afterRect.Bottom -gt $secondary.WorkingArea.Top -and
                $afterRect.Top -lt $secondary.WorkingArea.Bottom
        }
        if (-not $placement.IntersectsWorkArea) {
            throw "Secondary-monitor placement did not intersect the target work area."
        }
    }

    Start-Sleep -Seconds $WarmupSeconds
    $process.Refresh()
    $previousCpuMs = $process.TotalProcessorTime.TotalMilliseconds
    $previousAt = [DateTime]::UtcNow
    for ($index = 1; $index -le $VisibleSamples; $index++) {
        Add-ResourceSample -Phase "visible-before-hide" -Index $index -TargetProcess $process -WindowHandle $windowHandle
        if ($index -lt $VisibleSamples) {
            Start-Sleep -Milliseconds $IntervalMilliseconds
        }
    }

    $telemetryBeforeHide = Wait-ForFreshTelemetry -Process $process -FallbackHandle $windowHandle -Phase "before hide"
    [void][DarkboardTelemetrySoakNative]::ShowWindow($windowHandle, 0)
    Start-Sleep -Milliseconds 500
    if ([DarkboardTelemetrySoakNative]::IsWindowVisible($windowHandle)) {
        throw "The dashboard window did not become hidden."
    }
    Start-Sleep -Seconds $HiddenSettleSeconds
    $process.Refresh()
    $previousCpuMs = $process.TotalProcessorTime.TotalMilliseconds
    $previousAt = [DateTime]::UtcNow
    for ($index = 1; $index -le $HiddenSamples; $index++) {
        Add-ResourceSample -Phase "hidden" -Index $index -TargetProcess $process -WindowHandle $windowHandle
        if ($index -lt $HiddenSamples) {
            Start-Sleep -Milliseconds $IntervalMilliseconds
        }
    }

    [void][DarkboardTelemetrySoakNative]::ShowWindow($windowHandle, 9)
    [void][DarkboardTelemetrySoakNative]::SetForegroundWindow($windowHandle)
    $visibleDeadline = (Get-Date).AddSeconds(5)
    while (-not [DarkboardTelemetrySoakNative]::IsWindowVisible($windowHandle) -and (Get-Date) -lt $visibleDeadline) {
        Start-Sleep -Milliseconds 100
    }
    if (-not [DarkboardTelemetrySoakNative]::IsWindowVisible($windowHandle)) {
        throw "The dashboard window did not become visible after re-show."
    }
    # Take the first visible reading as a baseline so a cached or in-flight sample cannot pass alone.
    $telemetryAtReshow = Wait-ForFreshTelemetry -Process $process -FallbackHandle $windowHandle -Phase "after re-show"
    $telemetryAfterRecovery = Wait-ForFreshTelemetry -Process $process -FallbackHandle $windowHandle `
        -Phase "after re-show" -AfterSample ([Math]::Max($telemetryBeforeHide.Sample, $telemetryAtReshow.Sample))
    $process.Refresh()
    $previousCpuMs = $process.TotalProcessorTime.TotalMilliseconds
    $previousAt = [DateTime]::UtcNow
    for ($index = 1; $index -le $RecoverySamples; $index++) {
        Add-ResourceSample -Phase "visible-after-show" -Index $index -TargetProcess $process -WindowHandle $windowHandle
        if ($index -lt $RecoverySamples) {
            Start-Sleep -Milliseconds $IntervalMilliseconds
        }
    }

    $hidden = @($samples | Where-Object { $_.Phase -eq "hidden" })
    $visibleBefore = @($samples | Where-Object { $_.Phase -eq "visible-before-hide" })
    $recovery = @($samples | Where-Object { $_.Phase -eq "visible-after-show" })
    $allPrivate = @($samples | Where-Object { $_.PrivateMiB -ne $null })
    $report = [pscustomobject]@{
        Executable = $Executable
        MoveToSecondaryMonitor = [bool]$MoveToSecondaryMonitor
        Placement = $placement
        WarmupSeconds = $WarmupSeconds
        HiddenSettleSeconds = $HiddenSettleSeconds
        IntervalMilliseconds = $IntervalMilliseconds
        StatusBeforeHide = $telemetryBeforeHide.Status
        StatusAtReshow = $telemetryAtReshow.Status
        StatusAfterRecovery = $telemetryAfterRecovery.Status
        VisibleBeforeCpuMaxPercentOfOneCore = [math]::Round((($visibleBefore | Measure-Object -Property CpuPercentOfOneCore -Maximum).Maximum), 3)
        HiddenCpuMaxPercentOfOneCore = [math]::Round((($hidden | Measure-Object -Property CpuPercentOfOneCore -Maximum).Maximum), 3)
        RecoveryCpuMaxPercentOfOneCore = [math]::Round((($recovery | Measure-Object -Property CpuPercentOfOneCore -Maximum).Maximum), 3)
        PrivateMiBRange = "$(($allPrivate | Measure-Object -Property PrivateMiB -Minimum).Minimum)-$(($allPrivate | Measure-Object -Property PrivateMiB -Maximum).Maximum)"
        VisibleWorkingSetMiBRange = "$(($visibleBefore | Measure-Object -Property WorkingSetMiB -Minimum).Minimum)-$(($visibleBefore | Measure-Object -Property WorkingSetMiB -Maximum).Maximum)"
        HiddenWorkingSetMiBRange = "$(($hidden | Measure-Object -Property WorkingSetMiB -Minimum).Minimum)-$(($hidden | Measure-Object -Property WorkingSetMiB -Maximum).Maximum)"
        RecoveryWorkingSetMiBRange = "$(($recovery | Measure-Object -Property WorkingSetMiB -Minimum).Minimum)-$(($recovery | Measure-Object -Property WorkingSetMiB -Maximum).Maximum)"
        Samples = $samples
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
